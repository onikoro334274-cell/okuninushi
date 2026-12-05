#!/usr/bin/env python3
"""Fetch a GitLab project's data into the Okuninushi migration export format.

Usage:
    GITLAB_URL=https://gitlab.example.com GITLAB_TOKEN=... \\
        python3 fetch_gitlab.py --out EXPORT_DIR --project GROUP/NAME [--no-repo]
    GITLAB_URL=https://gitlab.example.com GITLAB_TOKEN=... \\
        python3 fetch_gitlab.py --out EXPORT_DIR --project-id 42 [--no-repo]

--project accepts a project path (group/name) or a numeric id;
--project-id takes a numeric id directly.  A path is normally fetched
through its URL-encoded form (group%2Fname), but some reverse proxies
in front of GitLab decode %2F back to / before forwarding, which makes
that request 404.  When a path lookup fails with 404 this script
falls back to searching the project list and resolving the path to
its numeric id, then retries by id.

The token is read from the GITLAB_TOKEN environment variable only; it
is never written to the export or printed.  Without a token, public
projects can still be fetched (members/emails will be partial).

Produces (see docs/migration.md for the format):
    EXPORT_DIR/manifest.json
    EXPORT_DIR/users.json
    EXPORT_DIR/projects/<key>/project.json
    EXPORT_DIR/projects/<key>/members.json
    EXPORT_DIR/projects/<key>/issues.json
    EXPORT_DIR/projects/<key>/wiki.json
    EXPORT_DIR/projects/<key>/pulls.json
    EXPORT_DIR/repos/<key>.git          (git clone --mirror)

Standard library only.
"""

from __future__ import annotations

import argparse
import os
import sys
import urllib.parse

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from fetch_common import (  # noqa: E402
    HttpClient,
    HttpError,
    date_only,
    die,
    iso_normalise,
    mirror_clone,
    sanitise_remote,
    user_ref,
    write_json,
)

ACCESS_LEVEL_NAMES = {
    10: "Guest",
    20: "Reporter",
    30: "Developer",
    40: "Maintainer",
    50: "Owner",
}


class GitLab:
    def __init__(self, base: str, token: str | None):
        headers = {"Accept": "application/json"}
        if token:
            headers["PRIVATE-TOKEN"] = token
        self.http = HttpClient(base + "/api/v4", headers)
        self.token = token

    def get_all(self, path: str, params: dict | None = None) -> list:
        out = []
        page_params = dict(params or {})
        page_params["per_page"] = 100
        page_params["page"] = 1
        while True:
            data, headers = self.http.get(path, page_params)
            if isinstance(data, list):
                out.extend(data)
            elif data is not None:
                out.append(data)
            nxt = headers.get("x-next-page")
            if not nxt:
                return out
            page_params["page"] = int(nxt)


def collect_user(users: dict, ref: dict | None, email: str | None = None) -> None:
    if not ref or ref.get("id") is None:
        return
    entry = users.setdefault(
        ref["id"], {"id": ref["id"], "login": ref.get("login"), "name": ref.get("name"), "email": None}
    )
    if email and not entry.get("email"):
        entry["email"] = email
    if ref.get("login") and not entry.get("login"):
        entry["login"] = ref["login"]
    if ref.get("name") and not entry.get("name"):
        entry["name"] = ref["name"]


def resolve_project(gl: GitLab, project_arg: str) -> dict | None:
    """Fetch a project by numeric id or path, with a list fallback.

    The direct path lookup uses the URL-encoded path (group%2Fname).
    Some reverse proxies decode %2F back to / before the request
    reaches GitLab, turning it into a 404; in that case search the
    project list for an exact path_with_namespace match and retry
    with the numeric id (which needs no encoding at all).
    """
    if project_arg.isdigit():
        project, _ = gl.http.get(f"/projects/{project_arg}")
        return project
    project_ref = urllib.parse.quote(project_arg, safe="")
    try:
        project, _ = gl.http.get(f"/projects/{project_ref}")
        return project
    except HttpError as exc:
        if exc.status != 404:
            raise
    name = project_arg.rsplit("/", 1)[-1]
    try:
        candidates = gl.get_all("/projects", {"search": name})
    except HttpError:
        return None
    for cand in candidates:
        if cand.get("path_with_namespace") == project_arg and cand.get("id") is not None:
            print(f"  note: path lookup for '{project_arg}' returned 404; "
                  f"resolved to project id {cand['id']} via the project list")
            project, _ = gl.http.get(f"/projects/{cand['id']}")
            return project
    return None


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--out", required=True, help="export directory")
    ap.add_argument("--project", help="project path (group/name) or numeric id")
    ap.add_argument("--project-id", type=int, default=None,
                    help="numeric project id (alternative to --project; avoids "
                         "encoded-path lookups entirely)")
    ap.add_argument("--no-repo", action="store_true", help="skip the git mirror clone")
    args = ap.parse_args()
    if args.project_id is None and not args.project:
        ap.error("one of --project or --project-id is required")

    base = os.environ.get("GITLAB_URL") or die("GITLAB_URL is not set")
    token = os.environ.get("GITLAB_TOKEN")
    gl = GitLab(base, token)

    project_arg = str(args.project_id) if args.project_id is not None else args.project
    try:
        project = resolve_project(gl, project_arg)
    except HttpError as exc:
        die(f"cannot fetch project {project_arg}: HTTP {exc.status}")
    if not project:
        die(f"project not found: {project_arg}")
    pid = project["id"]
    key = project["path"]
    print(f"GitLab project: {project.get('path_with_namespace')} (id {pid}) -> key '{key}'")

    users: dict[int, dict] = {}

    # ---- members -------------------------------------------------------
    members = []
    try:
        raw_members = gl.get_all(f"/projects/{pid}/members/all")
    except HttpError as exc:
        print(f"  WARNING: members not readable (HTTP {exc.status}); continuing without")
        raw_members = []
    for m in raw_members:
        ref = user_ref(m)
        email = None
        if token and m.get("id"):
            try:
                detail, _ = gl.http.get(f"/users/{m['id']}")
                email = (detail or {}).get("email") or (detail or {}).get("public_email")
            except HttpError:
                email = None
        collect_user(users, ref, email)
        level = m.get("access_level") or 30
        members.append(
            {
                "user": ref,
                "role": ACCESS_LEVEL_NAMES.get(level, "Developer"),
                "access_level": level,
            }
        )

    # ---- issues + notes -------------------------------------------------
    issues = []
    raw_issues = gl.get_all(f"/projects/{pid}/issues", {"scope": "all", "order_by": "created_at", "sort": "asc"})
    for raw in raw_issues:
        iid = raw["iid"]
        author = user_ref(raw.get("author"))
        collect_user(users, author)
        assignees = raw.get("assignees") or []
        assignee = user_ref(assignees[0]) if assignees else user_ref(raw.get("assignee"))
        collect_user(users, assignee)
        journals = []
        try:
            notes = gl.get_all(
                f"/projects/{pid}/issues/{iid}/notes", {"sort": "asc", "order_by": "created_at"}
            )
        except HttpError:
            notes = []
        for note in notes:
            n_author = user_ref(note.get("author"))
            collect_user(users, n_author)
            if note.get("system"):
                journals.append(
                    {
                        "kind": "detail",
                        "user": n_author,
                        "comment": None,
                        "details": (note.get("body") or "").strip(),
                        "created_at": iso_normalise(note.get("created_at")),
                    }
                )
            else:
                journals.append(
                    {
                        "kind": "comment",
                        "user": n_author,
                        "comment": note.get("body") or "",
                        "details": "",
                        "created_at": iso_normalise(note.get("created_at")),
                    }
                )
        stats = raw.get("time_stats") or {}
        estimate = stats.get("time_estimate") or 0
        issues.append(
            {
                "number": iid,
                "subject": raw.get("title") or "",
                "description": raw.get("description") or "",
                "tracker": None,
                "status": {"name": raw.get("state") or "opened", "closed": raw.get("state") == "closed"},
                "priority": None,
                "labels": raw.get("labels") or [],
                "author": author,
                "assignee": assignee,
                "parent_number": None,
                "start_date": None,
                "due_date": date_only(raw.get("due_date")),
                "estimated_hours": (estimate / 3600.0) if estimate else None,
                "done_ratio": None,
                "created_at": iso_normalise(raw.get("created_at")),
                "updated_at": iso_normalise(raw.get("updated_at")),
                "journals": journals,
                "time_entries": [],
                "time_spent_seconds": stats.get("total_time_spent") or 0,
            }
        )
    print(f"  issues: {len(issues)}")

    # ---- merge requests --------------------------------------------------
    pulls = []
    raw_mrs = gl.get_all(
        f"/projects/{pid}/merge_requests", {"scope": "all", "state": "all", "order_by": "created_at", "sort": "asc"}
    )
    for raw in raw_mrs:
        author = user_ref(raw.get("author"))
        collect_user(users, author)
        merged_by = user_ref(raw.get("merged_by"))
        collect_user(users, merged_by)
        comments = []
        try:
            notes = gl.get_all(
                f"/projects/{pid}/merge_requests/{raw['iid']}/notes",
                {"sort": "asc", "order_by": "created_at"},
            )
        except HttpError:
            notes = []
        for note in notes:
            if note.get("system"):
                continue
            n_author = user_ref(note.get("author"))
            collect_user(users, n_author)
            comments.append(
                {
                    "user": n_author,
                    "body": note.get("body") or "",
                    "kind": "comment",
                    "created_at": iso_normalise(note.get("created_at")),
                }
            )
        method = None
        if raw.get("squash"):
            method = "squash"
        elif raw.get("merge_commit_sha"):
            method = "merge"
        pulls.append(
            {
                "number": raw["iid"],
                "source_branch": raw.get("source_branch") or "",
                "target_branch": raw.get("target_branch") or "",
                "title": raw.get("title") or "",
                "body": raw.get("description") or "",
                "status": raw.get("state") or "opened",
                "author": author,
                "merged_by": merged_by,
                "merged_at": iso_normalise(raw.get("merged_at")),
                "merge_method": method,
                "created_at": iso_normalise(raw.get("created_at")),
                "updated_at": iso_normalise(raw.get("updated_at")),
                "comments": comments,
            }
        )
    print(f"  merge requests: {len(pulls)}")

    # ---- wiki -------------------------------------------------------------
    wiki_pages = []
    try:
        listing = gl.get_all(f"/projects/{pid}/wikis")
    except HttpError:
        listing = []
    titles: dict[str, str] = {}
    raw_pages = []
    for entry in listing:
        slug = entry.get("slug")
        if not slug:
            continue
        try:
            page, _ = gl.http.get(f"/projects/{pid}/wikis/{urllib.parse.quote(slug, safe='')}")
        except HttpError:
            continue
        raw_pages.append((slug, page or entry))
        titles[slug] = (page or entry).get("title") or slug
    for slug, page in raw_pages:
        parent_title = None
        if "/" in slug:
            parent_slug = slug.rsplit("/", 1)[0]
            parent_title = titles.get(parent_slug)
        wiki_pages.append(
            {
                "title": page.get("title") or slug,
                "parent_title": parent_title,
                "versions": [
                    {
                        "version": 1,
                        "body": page.get("content") or "",
                        "author": None,
                        "comment": "",
                        "created_at": None,
                    }
                ],
            }
        )
    print(f"  wiki pages: {len(wiki_pages)}")

    # ---- repository mirror -------------------------------------------------
    repo_info = None
    if not args.no_repo:
        clone_url = project.get("http_url_to_repo") or project.get("ssh_url_to_repo")
        if clone_url:
            dest = os.path.join(args.out, "repos", f"{key}.git")
            header = f"PRIVATE-TOKEN: {token}" if token else None
            if mirror_clone(clone_url, dest, header):
                sanitise_remote(dest)
                repo_info = {"name": key, "mirror": f"repos/{key}.git"}
            else:
                print("  WARNING: repository not mirrored; import will register no repo")
        else:
            print("  note: project has no repository URL; skipping mirror")

    # ---- write the export ---------------------------------------------------
    pdir = os.path.join(args.out, "projects", key)
    owner_ref = None
    for m in members:
        if m["role"] == "Owner":
            owner_ref = m["user"]
            break
    write_json(
        os.path.join(pdir, "project.json"),
        {
            "key": key,
            "name": project.get("name") or key,
            "description": project.get("description") or "",
            "owner": owner_ref,
            "created_at": iso_normalise(project.get("created_at")),
            "repo": repo_info,
        },
    )
    write_json(os.path.join(pdir, "members.json"), members)
    write_json(os.path.join(pdir, "issues.json"), issues)
    write_json(os.path.join(pdir, "wiki.json"), wiki_pages)
    write_json(os.path.join(pdir, "pulls.json"), pulls)
    write_json(os.path.join(args.out, "users.json"), sorted(users.values(), key=lambda u: u["id"] or 0))
    write_json(
        os.path.join(args.out, "manifest.json"),
        {
            "format": 1,
            "source": "gitlab",
            "source_url": base,
            "projects": [key],
        },
    )
    print(f"export written to {args.out} (project '{key}', users {len(users)})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
