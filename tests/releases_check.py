#!/usr/bin/env python3
"""Okuninushi release feature checks (DESIGN.md 5.43).

Covers:
  * source archive downloads (web + API): zip and tar.gz of a
    branch and a tag, streamed from `git archive`, with the
    GitHub-style `<repo>-<ref>` prefix and file name; unknown
    refs answer 404
  * release creation through the API: for an existing tag, for a
    new tag (created at target_commitish), duplicates refused
  * draft visibility: read-only members cannot see drafts on any
    surface (list / get / asset download), writers can
  * asset lifecycle: upload (raw body), list, download (bytes +
    download_count), delete; write-role enforcement
  * the web flow: list page, create form, detail page with a
    rendered Markdown table, multipart asset upload, publish of
    a draft, detail-by-id for a tag containing a slash
  * PATCH (edit + publish) and DELETE through the API

Standard library only. Usage:

    cargo build --release
    python3 tests/releases_check.py [--keep]

Exit code 0 = all checks passed.
"""

from __future__ import annotations

import http.client
import io
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import tarfile
import tempfile
import urllib.parse
import zipfile

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from recovery_check import (  # noqa: E402
    ADMIN_PW,
    BINARY,
    Client,
    login_admin,
    start_server,
    stop_server,
)

RESULTS: list[tuple[str, bool, str]] = []


def check(name: str, ok: bool, detail: str = "") -> bool:
    RESULTS.append((name, ok, detail))
    print(f"[{'PASS' if ok else 'FAIL'}] {name}" + (f" -- {detail}" if detail and not ok else ""))
    return ok


def free_port() -> int:
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


def run(cmd, cwd=None, env=None, expect_fail=False):
    proc = subprocess.run(
        cmd, cwd=cwd, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        text=True, timeout=120,
    )
    if not expect_fail and proc.returncode != 0:
        raise RuntimeError(f"command failed {cmd}: {proc.stderr.strip()[:400]}")
    return proc


def git(args, cwd):
    return run(["git"] + args, cwd=cwd)


def api(port, method, path, token, payload=None):
    c = Client(port)
    body = json.dumps(payload) if payload is not None else None
    status, _, raw = c.request(
        method, path, body=body,
        headers={"Authorization": f"Bearer {token}"},
        content_type="application/json" if payload is not None else None,
    )
    try:
        return status, json.loads(raw)
    except Exception:
        return status, {}


def raw(port, method, path, token=None, body=None, headers=None, client=None):
    """Binary-safe request; returns (status, headers, bytes)."""
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
    hdrs = dict(headers or {})
    if token:
        hdrs["Authorization"] = f"Bearer {token}"
    if client is not None and client.cookies:
        hdrs.setdefault(
            "Cookie", "; ".join(f"{k}={v}" for k, v in client.cookies.items()))
    conn.request(method, path, body=body, headers=hdrs)
    resp = conn.getresponse()
    data = resp.read()
    out_headers = dict((k.lower(), v) for k, v in resp.getheaders())
    conn.close()
    return resp.status, out_headers, data


def repo_id(port, token, key, name):
    status, data = api(port, "GET", f"/api/v1/projects/{key}/repos", token)
    assert status == 200, f"repos of {key}: {status} {data}"
    for r in data["repositories"]:
        if r["name"] == name:
            return r["id"]
    raise AssertionError(f"repo {key}/{name} not found in {data}")


def write_file(path, text):
    with open(path, "w") as fh:
        fh.write(text)


def commit_all(repo_dir, message):
    git(["add", "."], cwd=repo_dir)
    git(["commit", "-m", message], cwd=repo_dir)


def main() -> int:
    keep = "--keep" in sys.argv
    if not os.path.exists(BINARY):
        print(f"binary not found: {BINARY} (run `cargo build --release` first)")
        return 2
    tmp = tempfile.mkdtemp(prefix="okuninushi-releases-")
    port = free_port()
    env = dict(os.environ)
    env["OKUNINUSHI_DATA_DIR"] = os.path.join(tmp, "data")
    server = None
    try:
        run([BINARY, "create-admin", "admin", ADMIN_PW, "Admin"], env=env)
        server = start_server(tmp, env, port)
        admin = login_admin(port)
        status, _, _ = admin.post("/projects", admin.form(
            key="rel", name="REL", description="release checks"))
        assert status == 303, f"create project: {status}"
        status, _, _ = admin.post("/rel/repos", admin.form(name="app"))
        assert status == 303, f"create repo: {status}"
        status, _, body = admin.post("/settings/tokens", admin.form(name="rel"))
        m = re.search(r"okuninushi_[0-9a-f]{64}", body)
        assert m, "no token issued"
        token = m.group(0)
        rid = repo_id(port, token, "rel", "app")

        def clone_url(key, name):
            return f"http://admin:{token}@127.0.0.1:{port}/{key}/{name}.git"

        work = os.path.join(tmp, "work")
        os.makedirs(work)

        # --- seed the repository --------------------------------
        git(["clone", clone_url("rel", "app"), "seed"], cwd=work)
        seed = os.path.join(work, "seed")
        git(["config", "user.email", "a@example.com"], cwd=seed)
        git(["config", "user.name", "Admin"], cwd=seed)
        write_file(os.path.join(seed, "README.md"), "# app\n\nhello\n")
        os.makedirs(os.path.join(seed, "src"))
        write_file(os.path.join(seed, "src", "main.txt"), "code\n")
        commit_all(seed, "v1")
        git(["branch", "-M", "main"], cwd=seed)
        git(["push", "origin", "main"], cwd=seed)
        git(["tag", "v0.9"], cwd=seed)
        git(["push", "origin", "v0.9"], cwd=seed)
        check("seed: repository has main and tag v0.9", True)

        # --- archive downloads ----------------------------------
        status, hdrs, data = raw(port, "GET", "/rel/app/archive?ref=main", client=admin)
        check("web: branch archive downloads as zip",
              status == 200 and data[:2] == b"PK"
              and 'filename="app-main.zip"' in hdrs.get("content-disposition", ""),
              f"status={status} disp={hdrs.get('content-disposition')}")
        names = zipfile.ZipFile(io.BytesIO(data)).namelist()
        check("web: zip carries the <repo>-<ref> prefix and the files",
              "app-main/README.md" in names and "app-main/src/main.txt" in names,
              f"names={names}")
        status, hdrs, data = raw(
            port, "GET", "/rel/app/archive?ref=v0.9&format=tar.gz", client=admin)
        ok_tar = False
        if status == 200:
            try:
                tf = tarfile.open(fileobj=io.BytesIO(data), mode="r:gz")
                ok_tar = "app-v0.9/README.md" in tf.getnames()
            except tarfile.TarError:
                ok_tar = False
        check("web: tag archive downloads as tar.gz with prefix",
              status == 200 and ok_tar
              and 'filename="app-v0.9.tar.gz"' in hdrs.get("content-disposition", ""),
              f"status={status}")
        status, _, _ = raw(port, "GET", "/rel/app/archive?ref=nope", client=admin)
        check("web: archive of an unknown ref is 404", status == 404,
              f"status={status}")
        status, _, data = raw(port, "GET", f"/api/v1/repos/{rid}/archive?ref=main",
                              token=token)
        check("api: archive download works with a token",
              status == 200 and data[:2] == b"PK", f"status={status}")
        status, _ = api(port, "GET", f"/api/v1/repos/{rid}/archive?ref=nope", token)
        check("api: archive of an unknown ref is 404", status == 404,
              f"status={status}")

        # --- release creation via API ----------------------------
        status, rel1 = api(port, "POST", f"/api/v1/repos/{rid}/releases", token, {
            "tag_name": "v0.9", "name": "First release",
            "body": "notes\n\n| a | b |\n|---|---|\n| 1 | 2 |\n"})
        check("api: release for an existing tag is created",
              status == 201 and rel1.get("tag_name") == "v0.9"
              and rel1.get("draft") is False and rel1.get("published_at", 0) > 0,
              f"status={status} body={rel1}")
        rel1_id = rel1.get("id")
        status, dup = api(port, "POST", f"/api/v1/repos/{rid}/releases", token,
                          {"tag_name": "v0.9"})
        check("api: a second release for the same tag is refused",
              status == 422, f"status={status}")
        status, rel2 = api(port, "POST", f"/api/v1/repos/{rid}/releases", token, {
            "tag_name": "v1.0.0", "target_commitish": "main", "name": "One oh"})
        check("api: release for a new tag creates the tag",
              status == 201 and rel2.get("tag_name") == "v1.0.0",
              f"status={status} body={rel2}")
        out = git(["ls-remote", clone_url("rel", "app"), "refs/tags/v1.0.0"],
                  cwd=work)
        check("api: the new tag exists in the repository",
              "refs/tags/v1.0.0" in out.stdout, f"stdout={out.stdout!r}")
        status, _ = api(port, "POST", f"/api/v1/repos/{rid}/releases", token,
                        {"name": "no tag"})
        check("api: tag_name is required", status == 400, f"status={status}")
        status, _ = api(port, "POST", f"/api/v1/repos/{rid}/releases", token,
                        {"tag_name": "-bad..name"})
        check("api: an invalid tag name is refused", status == 400,
              f"status={status}")
        status, got = api(port, "GET",
                          f"/api/v1/repos/{rid}/releases/tags/v0.9", token)
        check("api: get by tag returns the release",
              status == 200 and got.get("id") == rel1_id, f"status={status}")
        status, listing = api(port, "GET", f"/api/v1/repos/{rid}/releases", token)
        tags = [r["tag_name"] for r in listing.get("releases", [])]
        check("api: list contains both releases",
              status == 200 and "v0.9" in tags and "v1.0.0" in tags,
              f"status={status} tags={tags}")

        # --- assets ----------------------------------------------
        payload = b"release notes file\n\x00\x01binary-safe\n"
        status, hdrs, raw_body = raw(
            port, "POST",
            f"/api/v1/repos/{rid}/releases/{rel1_id}/assets?name=notes.bin",
            token=token, body=payload,
            headers={"Content-Type": "application/octet-stream"})
        asset = json.loads(raw_body) if raw_body else {}
        check("api: asset upload stores the file",
              status == 201 and asset.get("size") == len(payload),
              f"status={status} body={asset}")
        asset_id = asset.get("id")
        status, listing = api(
            port, "GET", f"/api/v1/repos/{rid}/releases/{rel1_id}/assets", token)
        check("api: asset list shows the upload",
              status == 200 and len(listing.get("assets", [])) == 1
              and listing["assets"][0]["download_count"] == 0,
              f"status={status} body={listing}")
        status, _, data = raw(
            port, "GET",
            f"/api/v1/repos/{rid}/releases/{rel1_id}/assets/{asset_id}",
            token=token)
        check("api: asset download returns the exact bytes",
              status == 200 and data == payload, f"status={status}")
        status, listing = api(
            port, "GET", f"/api/v1/repos/{rid}/releases/{rel1_id}/assets", token)
        check("api: the download was counted",
              status == 200 and listing["assets"][0]["download_count"] == 1,
              f"body={listing}")
        status, _, data = raw(
            port, "GET", f"/rel/app/releases/{rel1_id}/assets/{asset_id}",
            client=admin)
        check("web: asset download returns the exact bytes",
              status == 200 and data == payload, f"status={status}")
        status, _ = api(port, "POST",
                        f"/api/v1/repos/{rid}/releases/{rel1_id}/assets?name=x",
                        token, None)
        # (raw-body endpoint: an empty JSON-less POST is a 400)
        check("api: asset upload without a body is refused",
              status in (400, 411, 413), f"status={status}")

        # --- draft visibility -------------------------------------
        status, draft = api(port, "POST", f"/api/v1/repos/{rid}/releases", token, {
            "tag_name": "v2.0.0", "target_commitish": "main",
            "name": "Secret draft", "draft": True})
        draft_id = draft.get("id")
        check("api: draft release is created",
              status == 201 and draft.get("draft") is True
              and draft.get("published_at") == 0, f"status={status} body={draft}")

        # A read-only member (viewer) with their own token.
        guest = Client(port)
        guest.get("/register")
        status, _, _ = guest.post("/register", guest.form(
            login="viewer1", password="viewer-pass-123", display_name="Viewer"))
        assert status == 303, f"register viewer: {status}"
        status, _, _ = guest.post("/login", guest.form(
            login="viewer1", password="viewer-pass-123"))
        assert status == 303, f"viewer login: {status}"
        status, _, _ = admin.post("/rel/members", admin.form(
            login="viewer1", role="viewer"))
        assert status == 303, f"add viewer member: {status}"
        status, _, body = guest.post("/settings/tokens", guest.form(name="v"))
        m = re.search(r"okuninushi_[0-9a-f]{64}", body)
        assert m, "no viewer token issued"
        vtoken = m.group(0)

        status, listing = api(port, "GET", f"/api/v1/repos/{rid}/releases", vtoken)
        vtags = [r["tag_name"] for r in listing.get("releases", [])]
        check("drafts are hidden from a viewer's list",
              status == 200 and "v2.0.0" not in vtags and "v0.9" in vtags,
              f"status={status} tags={vtags}")
        status, _ = api(port, "GET",
                        f"/api/v1/repos/{rid}/releases/{draft_id}", vtoken)
        check("a draft is 404 for a viewer", status == 404, f"status={status}")
        status, _, body = guest.get("/rel/app/releases")
        check("the viewer's web list hides the draft too",
              status == 200 and "Secret draft" not in body
              and "First release" in body, f"status={status}")
        status, _, body = guest.get(f"/rel/app/releases/id/{draft_id}")
        check("the draft detail page is 404 for a viewer",
              status == 404, f"status={status}")
        status, _ = api(port, "POST", f"/api/v1/repos/{rid}/releases", vtoken,
                        {"tag_name": "v9.9.9", "target_commitish": "main"})
        check("a viewer cannot create releases", status == 403,
              f"status={status}")
        status, hdrs, _ = raw(
            port, "POST",
            f"/api/v1/repos/{rid}/releases/{rel1_id}/assets?name=evil.bin",
            token=vtoken, body=b"x",
            headers={"Content-Type": "application/octet-stream"})
        check("a viewer cannot upload assets", status == 403,
              f"status={status}")

        # --- PATCH publish / edit ---------------------------------
        status, patched = api(port, "PATCH",
                              f"/api/v1/repos/{rid}/releases/{draft_id}",
                              token, {"draft": False, "prerelease": True,
                                      "name": "Two oh (published)"})
        check("api: PATCH publishes the draft and edits fields",
              status == 200 and patched.get("draft") is False
              and patched.get("prerelease") is True
              and patched.get("published_at", 0) > 0
              and patched.get("name") == "Two oh (published)",
              f"status={status} body={patched}")
        status, listing = api(port, "GET", f"/api/v1/repos/{rid}/releases", vtoken)
        vtags = [r["tag_name"] for r in listing.get("releases", [])]
        check("the published release becomes visible to the viewer",
              "v2.0.0" in vtags, f"tags={vtags}")

        # --- web flow ----------------------------------------------
        status, _, body = admin.get("/rel/app/releases")
        check("web: list page shows the releases",
              status == 200 and "v0.9" in body and "v1.0.0" in body,
              f"status={status}")
        status, _, body = admin.get("/rel/app/releases/new")
        check("web: create form renders tag and target selects",
              status == 200 and 'name="tag_existing"' in body
              and 'name="tag_new"' in body and 'name="target"' in body,
              f"status={status}")
        status, _, body = admin.get("/rel/app/releases/v0.9")
        check("web: detail renders the Markdown table in the notes",
              status == 200 and "<table" in body and "First release" in body,
              f"status={status}")
        check("web: detail offers the source archives",
              "archive?ref=v0.9&amp;format=zip" in body
              or "archive?ref=v0.9&format=zip" in body, "")
        # Create through the web form (new tag at main).
        status, hdrs, _ = admin.post("/rel/app/releases", admin.form(
            tag_existing="", tag_new="v1.1.0", target="main",
            name="Web made", body="from the form", draft="", prerelease=""))
        loc = hdrs.get("location", "")
        check("web: form creation redirects to the new release",
              status == 303 and loc == "/rel/app/releases/v1.1.0",
              f"status={status} location={loc}")
        # Web draft + publish.
        status, hdrs, _ = admin.post("/rel/app/releases", admin.form(
            tag_existing="", tag_new="v1.2.0", target="main",
            name="Web draft", body="", draft="1", prerelease=""))
        loc = hdrs.get("location", "")
        m = re.search(r"/releases/(\S+)$", loc)
        check("web: draft creation redirects to its detail",
              status == 303 and m is not None, f"status={status} location={loc}")
        status, web_draft = api(port, "GET",
                                f"/api/v1/repos/{rid}/releases/tags/v1.2.0", token)
        web_draft_id = web_draft.get("id")
        check("web: the draft is a draft through the API too",
              status == 200 and web_draft.get("draft") is True,
              f"status={status}")
        status, _, _ = admin.post(
            f"/rel/app/releases/{web_draft_id}/publish", admin.form())
        check("web: publish submit succeeds", status == 303, f"status={status}")
        status, web_draft = api(
            port, "GET", f"/api/v1/repos/{rid}/releases/{web_draft_id}", token)
        check("web: after publish the API shows it published",
              status == 200 and web_draft.get("draft") is False,
              f"status={status}")
        # Multipart asset upload through the web form.
        boundary = "----okuninushi-test-boundary"
        mp = (
            f"--{boundary}\r\n"
            f'Content-Disposition: form-data; name="csrf_token"\r\n\r\n'
            f"{admin.csrf()}\r\n"
            f"--{boundary}\r\n"
            f'Content-Disposition: form-data; name="file"; filename="web.bin"\r\n'
            f"Content-Type: application/octet-stream\r\n\r\n"
        ).encode() + b"web-upload-bytes" + f"\r\n--{boundary}--\r\n".encode()
        status, _, _ = raw(
            port, "POST", f"/rel/app/releases/{rel1_id}/assets",
            body=mp, client=admin,
            headers={"Content-Type": f"multipart/form-data; boundary={boundary}"})
        check("web: multipart asset upload succeeds", status == 303,
              f"status={status}")
        status, listing = api(
            port, "GET", f"/api/v1/repos/{rid}/releases/{rel1_id}/assets", token)
        names = [a["name"] for a in listing.get("assets", [])]
        check("web: the uploaded asset is listed through the API",
              "web.bin" in names, f"names={names}")

        # --- slash tag ----------------------------------------------
        status, slash = api(port, "POST", f"/api/v1/repos/{rid}/releases", token, {
            "tag_name": "release/1.0", "target_commitish": "main",
            "name": "Slash tag"})
        slash_id = slash.get("id")
        check("api: a tag containing a slash can be released",
              status == 201, f"status={status} body={slash}")
        status, _, body = admin.get(f"/rel/app/releases/id/{slash_id}")
        check("web: a slash tag's detail is reachable by id",
              status == 200 and "Slash tag" in body, f"status={status}")

        # --- deletes --------------------------------------------------
        status, _ = api(port, "DELETE",
                        f"/api/v1/repos/{rid}/releases/{rel1_id}/assets/{asset_id}",
                        token)
        check("api: asset delete succeeds", status == 200, f"status={status}")
        status, _, _ = raw(
            port, "GET",
            f"/api/v1/repos/{rid}/releases/{rel1_id}/assets/{asset_id}",
            token=token)
        check("api: a deleted asset is gone", status == 404, f"status={status}")
        status, _ = api(port, "DELETE",
                        f"/api/v1/repos/{rid}/releases/{slash_id}", token)
        check("api: release delete succeeds", status == 200, f"status={status}")
        status, _ = api(port, "GET",
                        f"/api/v1/repos/{rid}/releases/{slash_id}", token)
        check("api: a deleted release is gone", status == 404,
              f"status={status}")

        failed = [r for r in RESULTS if not r[1]]
        print(f"\n{len(RESULTS) - len(failed)}/{len(RESULTS)} checks passed")
        return 1 if failed else 0
    finally:
        stop_server(server)
        if not keep:
            shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
