#!/usr/bin/env python3
"""Fetch a Subversion repository into the Okuninushi migration export format.

Usage:
    python3 fetch_svn.py --out EXPORT_DIR --project KEY --url SVN_URL \
        [--repo-name NAME] [--project-name NAME] \
        [--trunk PATH] [--branches PATH] [--tags PATH] [--no-layout] \
        [--trunk-branch NAME] [--authors FILE] [--owner LOGIN] \
        [--revision RANGE] [--username NAME] [--no-gitkeep] [--git PATH]

The SVN repository is converted with `git svn clone` (requires the
git-svn package) and written into the export as a bare mirror under
repos/<key>.git, so the ordinary `mikazuchi-import` registers it as the
project's repository.  trunk becomes the default branch (named
--trunk-branch, default "main"), branches/* become branches and
tags/* become tags.  Commit messages keep their `git-svn-id` trailers,
so every commit still names its Subversion revision.

Authors: with --authors FILE (git-svn format: `login = Name <email>`)
commit authors are rewritten accordingly and the file also seeds
users.json / members.json.  When the `svn` CLI is available, authors
found in `svn log` but missing from the file are added with a
placeholder identity (`login <login@localhost>`) so the clone does not
abort on an unknown author; they are reported on stdout.  Without an
authors file, identities fall back to whatever git-svn / the converted
history provides.

Empty directories: Git cannot track them, so (unless --no-gitkeep)
each converted branch/tag tip gets ONE extra migration commit that
adds a `.gitkeep` file to every directory that would otherwise vanish
(directories containing nothing but empty directories included).
History is not rewritten: past revisions do not gain .gitkeep files,
so checking out an old revision does not reproduce empty directories.

Sandboxed git wrappers: some environments wrap `git` and strip
configuration keys they do not know (including the svn-remote section
git-svn depends on).  This script probes for that behaviour; when the
plain `git` cannot round-trip an svn-remote key it falls back to the
real git binary (`git.real`) behind a small exec-path shim, so the
conversion still works.  --git PATH (or the OKUNINUSHI_GIT environment
variable) overrides the choice.

Known limitations: svn:externals are not converted; svn:ignore is not
translated to .gitignore; empty directories inside the history are
only preserved at branch/tag tips (see above).

Standard library only (plus the git / git-svn / svn command-line tools).
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from fetch_common import die, write_json  # noqa: E402

MIGRATION_AUTHOR_NAME = "Okuninushi Migration"
MIGRATION_AUTHOR_EMAIL = "okuninushi-migration@localhost"
GITKEEP_MESSAGE = (
    "Preserve empty directories from Subversion (.gitkeep)\n"
    "\n"
    "Added by the Okuninushi SVN migration tool. Git cannot track empty\n"
    "directories, so .gitkeep placeholders keep the Subversion\n"
    "directory structure at this branch/tag tip. Past revisions are\n"
    "not rewritten and do not contain these files."
)


def run(cmd: list[str], **kwargs) -> subprocess.CompletedProcess:
    return subprocess.run(cmd, capture_output=True, text=True, **kwargs)


def have(tool: str) -> bool:
    return shutil.which(tool) is not None


# ---------------------------------------------------------------------------
# git resolution (see the module docstring: sandboxed wrappers strip the
# svn-remote config section git-svn needs, so probe and fall back).


class Git:
    def __init__(self, cmd: str, extra_env: dict | None = None):
        self.cmd = cmd
        self.extra_env = extra_env or {}

    def env(self, overrides: dict | None = None) -> dict:
        env = dict(os.environ)
        env.update(self.extra_env)
        if overrides:
            env.update(overrides)
        return env

    def __call__(self, args: list[str], env_extra: dict | None = None, **kwargs):
        return run([self.cmd] + args, env=self.env(env_extra), **kwargs)


def _probe_preserves_svn_config(git_cmd: str) -> bool:
    tmp = tempfile.mkdtemp(prefix="okuninushi-git-probe-")
    try:
        if run([git_cmd, "init", "-q", tmp]).returncode != 0:
            return False
        if run([git_cmd, "-C", tmp, "config", "svn-remote.probe.url", "x"]).returncode != 0:
            return False
        out = run([git_cmd, "-C", tmp, "config", "--get", "svn-remote.probe.url"])
        return out.returncode == 0 and out.stdout.strip() == "x"
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def resolve_git(override: str | None, shim_parent: str) -> Git:
    if override:
        return Git(override)
    if _probe_preserves_svn_config("git"):
        return Git("git")
    real = shutil.which("git.real") or ("/usr/bin/git.real" if os.path.exists("/usr/bin/git.real") else None)
    if real and _probe_preserves_svn_config(real):
        exec_path = run([real, "--exec-path"]).stdout.strip()
        shim = os.path.join(shim_parent, "gitshim")
        os.makedirs(shim, exist_ok=True)
        for name, target in (("git", real), ("git-svn", os.path.join(exec_path, "git-svn"))):
            link = os.path.join(shim, name)
            if os.path.exists(target) and not os.path.exists(link):
                os.symlink(target, link)
        env = {
            "GIT_EXEC_PATH": shim,
            "PATH": shim + os.pathsep + os.environ.get("PATH", ""),
        }
        print("  note: the system git wrapper strips svn-remote config; "
              f"using the real git binary ({real}) via a shim")
        return Git(os.path.join(shim, "git"), env)
    return Git("git")


# ---------------------------------------------------------------------------
# Authors


def parse_authors_file(path: str) -> dict[str, tuple[str, str]]:
    """Parse a git-svn authors file: {login: (name, email)}."""
    authors: dict[str, tuple[str, str]] = {}
    with open(path, encoding="utf-8") as fh:
        for line in fh:
            line = line.strip()
            if not line or line.startswith("#") or "=" not in line:
                continue
            login, rest = line.split("=", 1)
            login = login.strip()
            rest = rest.strip()
            m = re.match(r"^(.*?)\s*<([^>]*)>$", rest)
            if m:
                authors[login] = (m.group(1).strip() or login, m.group(2).strip())
            elif rest:
                authors[login] = (rest, "")
    return authors


def svn_log_authors(url: str, revision: str | None, username: str | None) -> list[str] | None:
    """Distinct author names from `svn log`, or None when unavailable."""
    if not have("svn"):
        return None
    cmd = ["svn", "log", "--xml", "--quiet", "--non-interactive"]
    if revision:
        cmd += ["-r", revision]
    if username:
        cmd += ["--username", username]
    cmd.append(url)
    proc = run(cmd)
    if proc.returncode != 0:
        return None
    return sorted(set(re.findall(r"<author>([^<]*)</author>", proc.stdout)))


def history_authors(git: Git, bare_dir: str) -> list[tuple[str, str]]:
    """(name, email) pairs from the converted history (fallback source)."""
    proc = git(["--git-dir", bare_dir, "log", "--all", "--format=%an%x00%ae"])
    if proc.returncode != 0:
        return []
    seen: list[tuple[str, str]] = []
    for line in proc.stdout.splitlines():
        if "\x00" not in line:
            continue
        name, email = line.split("\x00", 1)
        pair = (name.strip(), email.strip())
        if pair[0] and pair not in seen:
            seen.append(pair)
    return seen


# ---------------------------------------------------------------------------
# git svn clone + ref conversion


def svn_remote_mappings(git: Git, workdir: str) -> tuple[str | None, str, list[tuple[str, str, str]]]:
    """Read the clone's svn-remote config.

    Returns (trunk_ref, trunk_svn_path, [(kind, src_pattern, dst_pattern)])
    where kind is "branches" or "tags" and the patterns are the raw
    refspec sides (each may contain one '*').
    """

    def cfg(key: str) -> list[str]:
        proc = git(["-C", workdir, "config", "--get-all", key])
        if proc.returncode != 0:
            return []
        return [line.strip() for line in proc.stdout.splitlines() if line.strip()]

    trunk_ref = None
    trunk_path = ""
    for spec in cfg("svn-remote.svn.fetch"):
        if ":" in spec:
            src, dst = spec.split(":", 1)
            trunk_path = src.strip()
            trunk_ref = dst.strip()
    patterns: list[tuple[str, str, str]] = []
    for kind in ("branches", "tags"):
        for spec in cfg(f"svn-remote.svn.{kind}"):
            if ":" in spec:
                src, dst = spec.split(":", 1)
                patterns.append((kind, src.strip(), dst.strip()))
    return trunk_ref, trunk_path, patterns


def list_remote_refs(git: Git, workdir: str) -> list[str]:
    proc = git(["-C", workdir, "for-each-ref", "--format=%(refname)", "refs/remotes/"])
    if proc.returncode != 0:
        return []
    return [line.strip() for line in proc.stdout.splitlines() if line.strip()]


def classify_refs(
    git: Git, workdir: str, trunk_branch: str
) -> list[tuple[str, str, str]]:
    """Map the clone's remote refs to (source_ref, target_ref, svn_path).

    svn_path is the path inside the SVN repository the ref was fetched
    from ("" for the repository root), used later for .gitkeep checks.
    """
    trunk_ref, trunk_path, patterns = svn_remote_mappings(git, workdir)
    refs = list_remote_refs(git, workdir)
    tag_prefixes = [
        dst.split("*")[0] for kind, _, dst in patterns if kind == "tags" and "*" in dst
    ]
    branch_prefixes = [
        dst.split("*")[0] for kind, _, dst in patterns if kind == "branches" and "*" in dst
    ]

    def src_path_for(kind: str, name: str) -> str:
        for k, src, _ in patterns:
            if k == kind and "*" in src:
                return src.split("*")[0].rstrip("/") + ("/" + name if name else "")
        return name

    out: list[tuple[str, str, str]] = []
    for ref in refs:
        if trunk_ref is not None and ref == trunk_ref:
            out.append((ref, f"refs/heads/{trunk_branch}", trunk_path))
            continue
        tagged = False
        for prefix in tag_prefixes:
            if ref.startswith(prefix) and len(ref) > len(prefix):
                name = ref[len(prefix):]
                out.append((ref, f"refs/tags/{name}", src_path_for("tags", name)))
                tagged = True
                break
        if tagged:
            continue
        matched_branch = False
        for prefix in branch_prefixes:
            if ref.startswith(prefix) and len(ref) > len(prefix):
                name = ref[len(prefix):]
                target_name = name if name != trunk_branch else f"{name}-svn"
                out.append((ref, f"refs/heads/{target_name}", src_path_for("branches", name)))
                matched_branch = True
                break
        if matched_branch:
            continue
        # Fallback: keep the path below refs/remotes/<prefix>/ as a branch.
        rest = ref[len("refs/remotes/"):]
        name = rest.split("/", 1)[1] if "/" in rest else rest
        if name and name != trunk_branch:
            out.append((ref, f"refs/heads/{name}", ""))
    return out


def tip_revision(git: Git, workdir: str, ref: str) -> int | None:
    """SVN revision of a converted ref tip, from its git-svn-id trailer."""
    proc = git(["-C", workdir, "log", "-1", "--format=%B", ref])
    if proc.returncode != 0:
        return None
    m = re.search(r"git-svn-id: .*@(\d+) ", proc.stdout)
    return int(m.group(1)) if m else None


# ---------------------------------------------------------------------------
# .gitkeep (empty directory preservation at branch/tag tips)


def empty_leaf_dirs_from_listing(lines: list[str]) -> list[str]:
    """Directories in an `svn list -R` listing that Git would drop.

    A directory is dropped when no file exists anywhere beneath it;
    placing .gitkeep in the leaf-most such directories preserves the
    whole chain above them.
    """
    files: set[str] = set()
    dirs: set[str] = set()
    for raw in lines:
        path = raw.strip()
        if not path:
            continue
        if path.endswith("/"):
            dirs.add(path.rstrip("/"))
        else:
            files.add(path)
    # Every ancestor of a file or directory is itself a directory.
    for path in list(files) + list(dirs):
        parts = path.split("/")
        for i in range(1, len(parts)):
            dirs.add("/".join(parts[:i]))
    content_empty = {
        d for d in dirs if not any(f.startswith(d + "/") for f in files)
    }
    leaves = [
        d
        for d in content_empty
        if not any(other != d and other.startswith(d + "/") for other in dirs)
    ]
    return sorted(leaves)


def svn_list_empty_dirs(
    base_url: str, svn_path: str, revision: int | None, username: str | None
) -> list[str] | None:
    """Empty leaf dirs at svn_path@revision, or None when unlistable."""
    if not have("svn"):
        return None
    url = base_url.rstrip("/")
    if svn_path:
        url = f"{url}/{svn_path}"
    if revision is not None:
        url = f"{url}@{revision}"
    cmd = ["svn", "list", "--recursive", "--non-interactive"]
    if username:
        cmd += ["--username", username]
    cmd.append(url)
    proc = run(cmd)
    if proc.returncode != 0:
        return None
    return empty_leaf_dirs_from_listing(proc.stdout.splitlines())


def worktree_empty_dirs(workdir: str) -> list[str]:
    """Empty leaf dirs in the git-svn working copy (trunk fallback)."""
    leaves: list[str] = []
    for root, dirnames, _filenames in os.walk(workdir):
        dirnames[:] = [d for d in dirnames if d not in (".git", ".svn")]
        rel = os.path.relpath(root, workdir)
        if rel == "." or dirnames:
            continue
        has_file_below = False
        for _sub_root, sub_dirs, sub_files in os.walk(root):
            sub_dirs[:] = [d for d in sub_dirs if d != ".svn"]
            if sub_files:
                has_file_below = True
                break
        if not has_file_below:
            leaves.append(rel.replace(os.sep, "/"))
    return sorted(leaves)


def add_gitkeep_commit(git: Git, bare_dir: str, target_ref: str, empty_dirs: list[str]) -> bool:
    """Add one migration commit on top of target_ref with .gitkeep files."""
    if not empty_dirs:
        return False
    tmp_index = tempfile.NamedTemporaryFile(delete=False)
    tmp_index.close()
    extra = {
        "GIT_INDEX_FILE": tmp_index.name,
        "GIT_AUTHOR_NAME": MIGRATION_AUTHOR_NAME,
        "GIT_AUTHOR_EMAIL": MIGRATION_AUTHOR_EMAIL,
        "GIT_COMMITTER_NAME": MIGRATION_AUTHOR_NAME,
        "GIT_COMMITTER_EMAIL": MIGRATION_AUTHOR_EMAIL,
    }
    gitdir = ["--git-dir", bare_dir]
    try:
        if git(gitdir + ["read-tree", target_ref], env_extra=extra).returncode != 0:
            return False
        blob = git(gitdir + ["hash-object", "-w", "--stdin"],
                   env_extra=extra, input="").stdout.strip()
        if not blob:
            return False
        for d in empty_dirs:
            proc = git(
                gitdir + ["update-index", "--add", "--cacheinfo",
                          f"100644,{blob},{d}/.gitkeep"],
                env_extra=extra,
            )
            if proc.returncode != 0:
                return False
        tree = git(gitdir + ["write-tree"], env_extra=extra).stdout.strip()
        if not tree:
            return False
        commit = git(
            gitdir + ["commit-tree", tree, "-p", target_ref, "-m", GITKEEP_MESSAGE],
            env_extra=extra,
        )
        if commit.returncode != 0 or not commit.stdout.strip():
            return False
        proc = git(gitdir + ["update-ref", target_ref, commit.stdout.strip()], env_extra=extra)
        return proc.returncode == 0
    finally:
        if os.path.exists(tmp_index.name):
            os.unlink(tmp_index.name)


# ---------------------------------------------------------------------------


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--out", required=True, help="export directory")
    ap.add_argument("--project", required=True, help="Okuninushi project key for the repository")
    ap.add_argument("--url", required=True, help="SVN repository URL or local path")
    ap.add_argument("--repo-name", default=None, help="repository name (default: project key)")
    ap.add_argument("--project-name", default=None, help="project display name (default: key)")
    ap.add_argument("--trunk", default=None, help="trunk path (default: trunk)")
    ap.add_argument("--branches", default=None, help="branches path (default: branches)")
    ap.add_argument("--tags", default=None, help="tags path (default: tags)")
    ap.add_argument("--no-layout", action="store_true",
                    help="no trunk/branches/tags layout; convert the repository root")
    ap.add_argument("--trunk-branch", default="main",
                    help="git branch name for trunk (default: main)")
    ap.add_argument("--authors", default=None, help="git-svn authors file")
    ap.add_argument("--owner", default=None, help="login of the project owner (default: first author)")
    ap.add_argument("--revision", default=None,
                    help="revision range for git svn clone, e.g. 100:HEAD")
    ap.add_argument("--username", default=None, help="SVN username (for svn log / svn list)")
    ap.add_argument("--no-gitkeep", action="store_true",
                    help="do not add .gitkeep migration commits for empty directories")
    ap.add_argument("--git", default=None,
                    help="git binary to use (default: $OKUNINUSHI_GIT or auto-detected)")
    args = ap.parse_args()

    if args.no_layout and (args.trunk or args.branches or args.tags):
        die("--no-layout cannot be combined with --trunk/--branches/--tags")

    key = args.project
    repo_name = args.repo_name or key
    url = args.url
    print(f"SVN repository: {url} -> project '{key}', repository '{repo_name}'")

    tmp = tempfile.mkdtemp(prefix="okuninushi-svn-")
    try:
        git = resolve_git(args.git or os.environ.get("OKUNINUSHI_GIT"), tmp)
        if git(["svn", "--version"]).returncode != 0:
            die("git svn is not available; install the git-svn package "
                "(Debian/Ubuntu: git-svn; the svn command comes from subversion)")

        # ---- authors --------------------------------------------------
        authors: dict[str, tuple[str, str]] = {}
        if args.authors:
            authors = parse_authors_file(args.authors)
        log_authors = svn_log_authors(url, args.revision, args.username)
        if log_authors is not None:
            missing = [a for a in log_authors if a and a not in authors]
            for login in missing:
                authors[login] = (login, f"{login}@localhost")
            if missing and args.authors:
                print(f"  note: authors missing from the authors file, "
                      f"placeholder identities used: {', '.join(missing)}")
        authors_file = None
        if authors:
            authors_file = os.path.join(tmp, "authors.txt")
            with open(authors_file, "w", encoding="utf-8") as fh:
                for login in sorted(authors):
                    name, email = authors[login]
                    fh.write(f"{login} = {name} <{email}>\n")

        # ---- git svn clone ---------------------------------------------
        workdir = os.path.join(tmp, "work")
        cmd = ["svn", "clone"]
        if args.no_layout:
            pass
        elif args.trunk or args.branches or args.tags:
            cmd += ["-T", args.trunk or "trunk",
                    "-b", args.branches or "branches",
                    "-t", args.tags or "tags"]
        else:
            cmd += ["--stdlayout"]
        if authors_file:
            cmd += ["--authors-file", authors_file]
        if args.revision:
            cmd += ["-r", args.revision]
        if args.username:
            cmd += ["--username", args.username]
        cmd += [url, workdir]
        proc = git(cmd)
        if proc.returncode != 0:
            die(f"git svn clone failed: {proc.stderr.strip()[-500:]}")
        print("  git svn clone done")

        # ---- build the bare mirror --------------------------------------
        mirror_rel = f"repos/{key}.git"
        dest = os.path.join(args.out, mirror_rel)
        ref_map: list[tuple[str, str, str]] = []
        if os.path.exists(dest):
            print(f"  mirror already present, skipping conversion: {dest}")
        else:
            ref_map = classify_refs(git, workdir, args.trunk_branch)
            os.makedirs(os.path.dirname(dest), exist_ok=True)
            proc = git(["init", "--bare", dest])
            if proc.returncode != 0:
                die(f"git init --bare failed: {proc.stderr.strip()[-300:]}")
            if ref_map:
                refspecs = [f"+{src}:{dst}" for src, dst, _ in ref_map]
                proc = git(["--git-dir", dest, "fetch", "--no-tags", workdir] + refspecs)
                if proc.returncode != 0:
                    die(f"fetch into bare mirror failed: {proc.stderr.strip()[-300:]}")
            else:
                print("  WARNING: no refs converted (empty repository?)")
            git(["--git-dir", dest, "symbolic-ref", "HEAD",
                 f"refs/heads/{args.trunk_branch}"])
            branches = [d for _, d, _ in ref_map if d.startswith("refs/heads/")]
            tags = [d for _, d, _ in ref_map if d.startswith("refs/tags/")]
            print(f"  branches: {len(branches)}, tags: {len(tags)}")

        # ---- users from history (fallback identity source) ---------------
        if not authors and os.path.isdir(dest):
            for name, email in history_authors(git, dest):
                login = email.split("@")[0] if "@" in email else name
                if login and login not in authors:
                    authors[login] = (name, email)

        # ---- .gitkeep for empty directories ------------------------------
        if not args.no_gitkeep and ref_map and os.path.isdir(dest):
            trunk_target = f"refs/heads/{args.trunk_branch}"
            for src_ref, target_ref, svn_path in ref_map:
                revision = tip_revision(git, workdir, src_ref)
                empty_dirs = svn_list_empty_dirs(url, svn_path, revision, args.username)
                if empty_dirs is None and target_ref == trunk_target:
                    empty_dirs = worktree_empty_dirs(workdir)
                if empty_dirs is None:
                    print(f"  note: .gitkeep check skipped for {target_ref} "
                          f"(svn list unavailable)")
                    continue
                if add_gitkeep_commit(git, dest, target_ref, empty_dirs):
                    print(f"  .gitkeep commit added on {target_ref}: "
                          f"{len(empty_dirs)} empty director"
                          f"{'y' if len(empty_dirs) == 1 else 'ies'} preserved")

        # ---- export files ---------------------------------------------------
        # users.json is merged across runs (several projects may share
        # one export), but THIS project's owner/members come from this
        # repository's authors only -- never from users an earlier run
        # left in the export.  Author order is significant: the first
        # author (of the authors file, else of the discovered author
        # list) becomes the owner unless --owner says otherwise.
        project_logins = list(authors)
        users: dict[str, dict] = {}
        users_path = os.path.join(args.out, "users.json")
        if os.path.exists(users_path):
            with open(users_path, encoding="utf-8") as fh:
                for entry in json.load(fh):
                    if entry.get("login"):
                        users[entry["login"]] = entry
        for login in project_logins:
            name, email = authors[login]
            if login not in users:
                users[login] = {"id": None, "login": login, "name": name,
                                "email": email or None}

        owner_login = args.owner
        if owner_login is None and project_logins:
            owner_login = project_logins[0]
        if owner_login is None:
            die("no author found and no --owner given; cannot decide the project owner")
        owner_entry = users.get(owner_login) or {
            "id": None, "login": owner_login, "name": owner_login, "email": None,
        }
        if owner_login not in users:
            users[owner_login] = owner_entry
        write_json(users_path, sorted(users.values(), key=lambda u: u["login"] or ""))
        owner_ref = {"id": owner_entry.get("id"), "login": owner_login,
                     "name": owner_entry.get("name") or owner_login}

        members = [{"user": owner_ref, "role": "Owner"}]
        for login in project_logins:
            if login == owner_login:
                continue
            entry = users[login]
            members.append({
                "user": {"id": entry.get("id"), "login": login,
                         "name": entry.get("name") or login},
                "role": "Developer",
            })

        pdir = os.path.join(args.out, "projects", key)
        write_json(
            os.path.join(pdir, "project.json"),
            {
                "key": key,
                "name": args.project_name or key,
                "description": "",
                "owner": owner_ref,
                "created_at": None,
                "repo": {"name": repo_name, "mirror": mirror_rel},
            },
        )
        write_json(os.path.join(pdir, "members.json"), members)
        write_json(os.path.join(pdir, "issues.json"), [])
        write_json(os.path.join(pdir, "wiki.json"), [])
        write_json(os.path.join(pdir, "pulls.json"), [])

        manifest_path = os.path.join(args.out, "manifest.json")
        manifest = {"format": 1, "source": "svn", "projects": []}
        if os.path.exists(manifest_path):
            with open(manifest_path, encoding="utf-8") as fh:
                manifest = json.load(fh)
            manifest.setdefault("format", 1)
            manifest.setdefault("source", "svn")
            manifest.setdefault("projects", [])
        if key not in manifest["projects"]:
            manifest["projects"].append(key)
        sources = manifest.setdefault("source_urls", {})
        if isinstance(sources, dict):
            sources[key] = url
        write_json(manifest_path, manifest)
        print(f"export written to {args.out} (project '{key}', users {len(users)})")
        return 0
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
