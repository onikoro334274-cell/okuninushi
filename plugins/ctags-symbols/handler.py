#!/usr/bin/env python3
"""ctags-symbols — sample provider plugin for Okuninushi.

Two call shapes, decided by the environment the host sets:

- Event delivery (OKUNINUSHI_EVENT is set): on `repo.push`, schedule an
  index rebuild and return immediately. Event delivery is time-boxed
  by the host, so the actual work (clone + universal-ctags) runs in
  a detached worker process (`--index` below) and appends progress
  to plugin.log next to this file.
- Provider query (OKUNINUSHI_QUERY=code.symbols): read the JSON query
  from stdin and print exactly one JSON response on stdout — the
  host reads nothing else from stdout, so diagnostics go to
  plugin.log, never to stdout.

Index layout, per project/repository pair, under index/:
    <project-key>--<repo>.jsonl      one JSON tag per line
    <project-key>--<repo>.meta.json  {"sha": ..., "built_at": ...}

Configuration lives in config.json next to this file (see
config.example.json): the base URL of this Okuninushi instance, the
login of a dedicated plugin user, and the file holding that user's
API token. The token is used only by the indexing worker, as an
HTTP Basic password for `git clone` — the same credential shape as
any API client. Query answers never touch the network.

Requires: Python 3 standard library only, git, universal-ctags.
"""

import base64
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time

PLUGIN_DIR = os.path.dirname(os.path.abspath(__file__))
INDEX_DIR = os.path.join(PLUGIN_DIR, "index")
LOG_PATH = os.path.join(PLUGIN_DIR, "plugin.log")
CONFIG_PATH = os.path.join(PLUGIN_DIR, "config.json")
LOCK_STALE_SECS = 600


def log(msg):
    try:
        with open(LOG_PATH, "a", encoding="utf-8") as fh:
            fh.write("%s %s\n" % (time.strftime("%Y-%m-%d %H:%M:%S"), msg))
    except OSError:
        pass


def load_config():
    try:
        with open(CONFIG_PATH, encoding="utf-8") as fh:
            cfg = json.load(fh)
    except (OSError, ValueError) as e:
        log("config.json unreadable: %s" % e)
        return None
    token_file = cfg.get("token_file") or "token.txt"
    if not os.path.isabs(token_file):
        token_file = os.path.join(PLUGIN_DIR, token_file)
    try:
        with open(token_file, encoding="utf-8") as fh:
            token = fh.read().strip()
    except OSError as e:
        log("token file unreadable: %s" % e)
        return None
    if not cfg.get("base_url") or not cfg.get("login") or not token:
        log("config.json incomplete (base_url / login / token required)")
        return None
    cfg["_token"] = token
    return cfg


def index_paths(project_key, repo_name):
    stem = "%s--%s" % (project_key, repo_name)
    return (
        os.path.join(INDEX_DIR, stem + ".jsonl"),
        os.path.join(INDEX_DIR, stem + ".meta.json"),
    )


# ---------------- event side: schedule the rebuild ----------------

def handle_event(payload):
    if payload.get("event") != "repo.push":
        return
    project = payload.get("project") or {}
    push = payload.get("push") or {}
    key = project.get("key")
    repo = push.get("repository")
    commits = push.get("commits") or []
    # The push payload lists the genuinely new commits, newest
    # first (git log order); the first one is the pushed tip this
    # index build targets. (A multi-branch push indexes the newest
    # tip — the next push to another branch rebuilds for that one.)
    sha = commits[0].get("sha") if commits else None
    if not key or not repo or not sha:
        log("repo.push payload missing key/repo/commits; skipped")
        return
    # Detach: the host time-boxes event delivery, and clone+ctags
    # can take longer. The worker runs in its own session and logs
    # to plugin.log; this process exits right away.
    logfh = open(LOG_PATH, "a", encoding="utf-8")
    subprocess.Popen(
        [sys.executable, os.path.abspath(__file__), "--index", key, repo, sha],
        cwd=PLUGIN_DIR,
        stdin=subprocess.DEVNULL,
        stdout=logfh,
        stderr=subprocess.STDOUT,
        start_new_session=True,
    )


# ---------------- indexing worker ----------------

def run(cmd, cwd=None, timeout=180):
    return subprocess.run(
        cmd, cwd=cwd, timeout=timeout,
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
    )


def do_index(project_key, repo_name, sha):
    tag = "%s/%s@%s" % (project_key, repo_name, sha[:10])
    cfg = load_config()
    if cfg is None:
        log("index %s aborted: no usable config" % tag)
        return
    if shutil.which("ctags") is None:
        log("index %s aborted: universal-ctags (ctags) not installed" % tag)
        return
    os.makedirs(INDEX_DIR, exist_ok=True)
    lock_path = os.path.join(INDEX_DIR, "%s--%s.lock" % (project_key, repo_name))
    try:
        fd = os.open(lock_path, os.O_CREAT | os.O_EXCL | os.O_WRONLY)
        os.close(fd)
    except FileExistsError:
        try:
            if time.time() - os.path.getmtime(lock_path) < LOCK_STALE_SECS:
                log("index %s skipped: another run is in progress" % tag)
                return
            os.unlink(lock_path)
            fd = os.open(lock_path, os.O_CREAT | os.O_EXCL | os.O_WRONLY)
            os.close(fd)
        except OSError as e:
            log("index %s aborted: lock handling failed: %s" % (tag, e))
            return
    workdir = tempfile.mkdtemp(prefix="ctags-symbols-")
    try:
        basic = base64.b64encode(
            ("%s:%s" % (cfg["login"], cfg["_token"])).encode("utf-8")
        ).decode("ascii")
        url = "%s/%s/%s.git" % (cfg["base_url"].rstrip("/"), project_key, repo_name)
        clone_dir = os.path.join(workdir, "repo")
        r = run([
            "git", "-c", "http.extraHeader=Authorization: Basic " + basic,
            "clone", "--quiet", url, clone_dir,
        ])
        if r.returncode != 0:
            log("index %s failed at clone: %s" % (tag, r.stderr.strip()[:300]))
            return
        # The clone persisted the -c header into .git/config; the
        # checkout below needs no network, so drop the credential.
        run(["git", "-C", clone_dir, "config", "--unset", "http.extraHeader"])
        r = run(["git", "-C", clone_dir, "checkout", "--quiet", sha])
        if r.returncode != 0:
            log("index %s failed at checkout: %s" % (tag, r.stderr.strip()[:300]))
            return
        tags_file = os.path.join(workdir, "tags.json")
        r = run([
            "ctags", "-R", "--output-format=json", "--fields=+nKsS",
            "--exclude=.git", "-f", tags_file, ".",
        ], cwd=clone_dir)
        if r.returncode != 0:
            log("index %s failed at ctags: %s" % (tag, r.stderr.strip()[:300]))
            return
        entries = []
        with open(tags_file, encoding="utf-8") as fh:
            for line in fh:
                line = line.strip()
                if not line:
                    continue
                try:
                    t = json.loads(line)
                except ValueError:
                    continue
                if t.get("_type") != "tag" or not t.get("name"):
                    continue
                path = t.get("path") or ""
                if path.startswith("./"):
                    path = path[2:]
                if not path or not isinstance(t.get("line"), int):
                    continue
                entries.append({
                    "name": t["name"],
                    "path": path,
                    "line": t["line"],
                    "kind": t.get("kind") or "",
                    "signature": t.get("signature") or "",
                    "scope": t.get("scope") or "",
                })
        index_path, meta_path = index_paths(project_key, repo_name)
        tmp_path = index_path + ".tmp"
        with open(tmp_path, "w", encoding="utf-8") as fh:
            for e in entries:
                fh.write(json.dumps(e, ensure_ascii=False) + "\n")
        os.replace(tmp_path, index_path)
        meta_tmp = meta_path + ".tmp"
        with open(meta_tmp, "w", encoding="utf-8") as fh:
            json.dump({"sha": sha, "built_at": int(time.time())}, fh)
        os.replace(meta_tmp, meta_path)
        log("index %s built: %d entries" % (tag, len(entries)))
    except subprocess.TimeoutExpired:
        log("index %s aborted: subprocess timeout" % tag)
    except Exception as e:  # never crash noisily; the log is the UI
        log("index %s aborted: %s" % (tag, e))
    finally:
        shutil.rmtree(workdir, ignore_errors=True)
        try:
            os.unlink(lock_path)
        except OSError:
            pass


# ---------------- query side ----------------

def handle_query(payload):
    response = {"version": 1, "results": [], "total": 0, "truncated": False}
    try:
        project = payload.get("project") or {}
        repository = payload.get("repository") or {}
        params = payload.get("params") or {}
        key = project.get("key") or ""
        repo = repository.get("name") or ""
        text = params.get("text") or ""
        mode = params.get("mode") or "definition"
        try:
            limit = int(params.get("limit") or 50)
        except (TypeError, ValueError):
            limit = 50
        index_path, meta_path = index_paths(key, repo)
        entries = []
        if os.path.exists(index_path):
            with open(index_path, encoding="utf-8") as fh:
                for line in fh:
                    line = line.strip()
                    if not line:
                        continue
                    try:
                        entries.append(json.loads(line))
                    except ValueError:
                        continue
        matches = []
        for e in entries:
            name = e.get("name") or ""
            if mode == "search":
                if text and text not in name:
                    continue
            else:  # definition: exact name match
                if name != text:
                    continue
            matches.append(e)
        if mode == "search":
            # Exact-name matches first, then by path and line.
            matches.sort(key=lambda e: (
                0 if e.get("name") == text else 1,
                e.get("path") or "", e.get("line") or 0,
            ))
        else:
            matches.sort(key=lambda e: (e.get("path") or "", e.get("line") or 0))
        total = len(matches)
        hits = matches[:max(limit, 0)]
        response["results"] = [{
            "path": e.get("path") or "",
            "line": e.get("line") or 0,
            "kind": e.get("kind") or "",
            "name": e.get("name") or "",
            "signature": e.get("signature") or "",
            "scope": e.get("scope") or "",
        } for e in hits]
        response["total"] = total
        response["truncated"] = total > len(hits)
        if os.path.exists(meta_path):
            with open(meta_path, encoding="utf-8") as fh:
                meta = json.load(fh)
            if meta.get("sha"):
                response["index"] = {
                    "sha": meta["sha"],
                    "built_at": meta.get("built_at") or 0,
                }
    except Exception as e:
        # A broken index must not break the host's search page: the
        # host treats an unparseable/absent answer as "no results",
        # so answer with the empty response and log the cause.
        log("query failed: %s" % e)
        response = {"version": 1, "results": [], "total": 0, "truncated": False}
    sys.stdout.write(json.dumps(response, ensure_ascii=False) + "\n")
    sys.stdout.flush()


def main():
    if len(sys.argv) >= 2 and sys.argv[1] == "--index":
        # Worker mode: --index <project-key> <repo> <sha>
        if len(sys.argv) == 5:
            do_index(sys.argv[2], sys.argv[3], sys.argv[4])
        return
    raw = sys.stdin.read()
    try:
        payload = json.loads(raw) if raw.strip() else {}
    except ValueError:
        payload = {}
    if os.environ.get("OKUNINUSHI_QUERY"):
        handle_query(payload)
    else:
        handle_event(payload)


if __name__ == "__main__":
    main()
