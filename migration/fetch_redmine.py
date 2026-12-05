#!/usr/bin/env python3
"""Fetch a Redmine project's data into the Okuninushi migration export format.

Usage:
    REDMINE_URL=https://redmine.example.com REDMINE_API_KEY=... \\
        python3 fetch_redmine.py --out EXPORT_DIR --project IDENTIFIER \\
        [--repo-url IDENTIFIER=https://example.com/repo.git]

The API key is read from the REDMINE_API_KEY environment variable only;
it is never written to the export or printed.  Listing users and reading
email addresses requires an admin key; without one the export falls back
to the user references embedded in issues/memberships, whose logins are
then resolved per user (GET /users/:id.json) where possible.  Logins
that stay unknown are reported with a warning at the end of the run;
the importer mints generated logins (imported-redmine-<id>) for them.

Issue journals (notes and field changes) are NOT returned by the issue
list endpoint -- Redmine only honours include=journals on the single
issue endpoint -- so every issue is fetched once more individually.
That is one extra request per issue; correctness over speed.

Redmine does not expose a project's repository URL through the REST
API, so repositories are mirrored only when --repo-url is given for the
project.  If the URL contains credentials they are used for the clone
only; the stored remote is rewritten without the userinfo part.

Redmine custom fields have no counterpart in Okuninushi: their values are
appended to the issue description in a clearly marked section (see
docs/migration.md).  Issue journals become Okuninushi journals: entries
with notes become comments, entries with only field changes become
detail lines.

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


class Redmine:
    def __init__(self, base: str, api_key: str | None):
        headers = {"Accept": "application/json"}
        if api_key:
            headers["X-Redmine-API-Key"] = api_key
        self.http = HttpClient(base, headers)

    def get_all(self, path: str, key: str, params: dict | None = None) -> list:
        out = []
        offset = 0
        while True:
            page_params = dict(params or {})
            page_params["limit"] = 100
            page_params["offset"] = offset
            data, _ = self.http.get(path, page_params)
            if not isinstance(data, dict):
                return out
            items = data.get(key) or []
            out.extend(items)
            total = data.get("total_count", len(out))
            offset += len(items)
            if not items or offset >= total:
                return out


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


def canonical(users: dict, ref: dict | None) -> dict | None:
    """Enrich a user reference with login/name from the user directory.

    Redmine embeds only {id, name} in most objects; the login lives in
    the users list.  The importer keys users by login, so references
    are completed here whenever the directory knows the id.
    """
    if not ref:
        return None
    entry = users.get(ref.get("id")) if ref.get("id") is not None else None
    if not entry:
        return ref
    return {
        "id": ref.get("id"),
        "login": entry.get("login") or ref.get("login"),
        "name": entry.get("name") or ref.get("name"),
    }


def detail_line(detail: dict) -> str:
    """Render one Redmine journal detail (field change) as a text line."""
    prop = detail.get("property")
    name = detail.get("name") or ""
    old = detail.get("old_value")
    new = detail.get("new_value")
    if prop == "attr":
        label = name
    elif prop == "cf":
        label = f"custom field {name}"
    elif prop == "attachment":
        label = f"attachment {name}"
    else:
        label = f"{prop} {name}".strip()
    if old and new:
        return f"{label}: {old} -> {new}"
    if new:
        return f"{label}: {new}"
    if old:
        return f"{label}: (cleared; was {old})"
    return label


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--out", required=True, help="export directory")
    ap.add_argument("--project", required=True, help="project identifier")
    ap.add_argument(
        "--repo-url",
        action="append",
        default=[],
        metavar="IDENTIFIER=URL",
        help="repository URL to mirror for a project (repeatable)",
    )
    ap.add_argument(
        "--login",
        action="append",
        default=[],
        metavar="ID=LOGIN",
        help="set the login for a user id by hand (repeatable); applied "
        "after automatic resolution, so it wins over it — for ids whose "
        "login the API would not reveal",
    )
    args = ap.parse_args()

    login_overrides: dict[int, str] = {}
    for pair in args.login:
        if "=" not in pair:
            die(f"--login expects ID=LOGIN, got: {pair}")
        raw_id, login = pair.split("=", 1)
        try:
            uid = int(raw_id)
        except ValueError:
            die(f"--login expects a numeric user id, got: {pair}")
        if not login.strip():
            die(f"--login expects a non-empty login, got: {pair}")
        login_overrides[uid] = login.strip()

    base = os.environ.get("REDMINE_URL") or die("REDMINE_URL is not set")
    api_key = os.environ.get("REDMINE_API_KEY")
    rm = Redmine(base, api_key)
    ident = args.project
    repo_urls = {}
    for pair in args.repo_url:
        if "=" in pair:
            k, v = pair.split("=", 1)
            repo_urls[k] = v

    try:
        data, _ = rm.http.get(f"/projects/{urllib.parse.quote(ident, safe='')}.json")
    except HttpError as exc:
        die(f"cannot fetch project {ident}: HTTP {exc.status}")
    project = (data or {}).get("project")
    if not project:
        die(f"project not found: {ident}")
    pid = project["id"]
    key = project["identifier"]
    print(f"Redmine project: {project.get('name')} (id {pid}) -> key '{key}'")

    users: dict[int, dict] = {}

    # ---- user directory (admin only; best effort) ----------------------
    try:
        for u in rm.get_all("/users.json", "users", {"status": "*"}):
            collect_user(users, {"id": u.get("id"), "login": u.get("login"), "name": (
                f"{u.get('firstname', '')} {u.get('lastname', '')}".strip() or u.get("login")
            )}, u.get("mail"))
    except HttpError as exc:
        print(f"  note: user list not readable (HTTP {exc.status}); using embedded references")

    # ---- members ---------------------------------------------------------
    members = []
    try:
        raw_members = rm.get_all(f"/projects/{pid}/memberships.json", "memberships")
    except HttpError as exc:
        print(f"  WARNING: memberships not readable (HTTP {exc.status}); continuing without")
        raw_members = []
    for m in raw_members:
        u = m.get("user")
        if not u:
            continue
        ref = user_ref(u)
        collect_user(users, ref)
        ref = canonical(users, ref)
        for role in m.get("roles") or []:
            members.append({"user": ref, "role": role.get("name") or "Developer"})

    # ---- issues + journals + time entries --------------------------------
    issues = []
    raw_issues = rm.get_all(
        "/issues.json",
        "issues",
        {"project_id": pid, "status_id": "*", "sort": "id:asc"},
    )
    for raw in raw_issues:
        author = user_ref(raw.get("author"))
        collect_user(users, author)
        author = canonical(users, author)
        assignee = user_ref(raw.get("assigned_to"))
        collect_user(users, assignee)
        assignee = canonical(users, assignee)
        description = raw.get("description") or ""
        custom = raw.get("custom_fields") or []
        if custom:
            lines = ["", "---", "Custom fields (from Redmine):"]
            for cf in custom:
                value = cf.get("value")
                if isinstance(value, list):
                    value = ", ".join(str(v) for v in value)
                lines.append(f"- {cf.get('name')}: {value if value is not None else ''}")
            description = description + "\n".join(lines)
        # Journals are only available from the single-issue endpoint
        # (the list endpoint silently ignores include=journals), so
        # fetch this issue once more on its own.  Fall back to any
        # journals embedded in the list response if the detail fetch
        # fails or carries none.
        journals_raw = None
        try:
            detail, _ = rm.http.get(f"/issues/{raw['id']}.json", {"include": "journals"})
            detail_issue = (detail or {}).get("issue") or {}
            if "journals" in detail_issue:
                journals_raw = detail_issue.get("journals")
        except HttpError:
            journals_raw = None
        if journals_raw is None:
            journals_raw = raw.get("journals")
        journals = []
        for j in journals_raw or []:
            j_user = user_ref(j.get("user"))
            collect_user(users, j_user)
            j_user = canonical(users, j_user)
            details = "\n".join(detail_line(d) for d in j.get("details") or [])
            notes = (j.get("notes") or "").strip()
            if notes:
                journals.append(
                    {
                        "kind": "comment",
                        "user": j_user,
                        "comment": notes,
                        "details": details,
                        "created_at": iso_normalise(j.get("created_on")),
                    }
                )
            elif details:
                journals.append(
                    {
                        "kind": "detail",
                        "user": j_user,
                        "comment": None,
                        "details": details,
                        "created_at": iso_normalise(j.get("created_on")),
                    }
                )
        time_entries = []
        try:
            raw_entries = rm.get_all("/time_entries.json", "time_entries", {"issue_id": raw["id"]})
        except HttpError:
            raw_entries = []
        for te in raw_entries:
            te_user = user_ref(te.get("user"))
            collect_user(users, te_user)
            te_user = canonical(users, te_user)
            time_entries.append(
                {
                    "user": te_user,
                    "spent_on": date_only(te.get("spent_on")),
                    "hours": te.get("hours"),
                    "activity": (te.get("activity") or {}).get("name"),
                    "comment": te.get("comments") or "",
                    "created_at": iso_normalise(te.get("created_on")),
                }
            )
        status = raw.get("status") or {}
        issues.append(
            {
                "number": raw["id"],
                "subject": raw.get("subject") or "",
                "description": description,
                "tracker": (raw.get("tracker") or {}).get("name"),
                "status": {
                    "name": status.get("name") or "New",
                    "closed": bool(status.get("is_closed")),
                },
                "priority": (raw.get("priority") or {}).get("name"),
                "labels": [],
                "author": author,
                "assignee": assignee,
                "parent_number": (raw.get("parent") or {}).get("id"),
                "start_date": date_only(raw.get("start_date")),
                "due_date": date_only(raw.get("due_date")),
                "estimated_hours": raw.get("estimated_hours"),
                "done_ratio": raw.get("done_ratio"),
                "created_at": iso_normalise(raw.get("created_on")),
                "updated_at": iso_normalise(raw.get("updated_on")),
                "journals": journals,
                "time_entries": time_entries,
                "time_spent_seconds": 0,
            }
        )
    print(f"  issues: {len(issues)}")

    # ---- wiki (all versions) ----------------------------------------------
    wiki_pages = []
    try:
        index, _ = rm.http.get(f"/projects/{urllib.parse.quote(ident, safe='')}/wiki/index.json")
        listing = (index or {}).get("wiki_pages") or []
    except HttpError:
        listing = []
    for entry in listing:
        title = entry.get("title")
        if not title:
            continue
        quoted = urllib.parse.quote(title, safe="")
        try:
            data, _ = rm.http.get(f"/projects/{urllib.parse.quote(ident, safe='')}/wiki/{quoted}.json")
        except HttpError:
            continue
        page = (data or {}).get("wiki_page") or {}
        current = page.get("version") or 1
        versions = []
        for v in range(1, current + 1):
            if v == current:
                vpage = page
            else:
                try:
                    vdata, _ = rm.http.get(
                        f"/projects/{urllib.parse.quote(ident, safe='')}/wiki/{quoted}/{v}.json"
                    )
                    vpage = (vdata or {}).get("wiki_page") or {}
                except HttpError:
                    continue
            v_author = user_ref(vpage.get("author"))
            collect_user(users, v_author)
            v_author = canonical(users, v_author)
            versions.append(
                {
                    "version": v,
                    "body": vpage.get("text") or "",
                    "author": v_author,
                    "comment": vpage.get("comments") or "",
                    "created_at": iso_normalise(
                        vpage.get("created_on") or vpage.get("updated_on")
                    ),
                }
            )
        parent = page.get("parent") or {}
        wiki_pages.append(
            {"title": title, "parent_title": parent.get("title"), "versions": versions}
        )
    print(f"  wiki pages: {len(wiki_pages)}")

    # ---- resolve logins the user list could not provide ----------------
    # Without an admin key /users.json is unreadable, and the references
    # embedded in memberships/issues carry only {id, name} -- no login.
    # Try the per-user endpoint for every id whose login is still
    # unknown, then push whatever was resolved into the references
    # already embedded in members / issues / wiki pages.
    #
    # ORDERING INVARIANT: this block must stay AFTER all collection
    # (issues including their journals, time entries, wiki pages).
    # Journal authors in particular are only reachable through the
    # per-issue detail fetch above; if the login fill ran before it,
    # note authors would keep login: null in the export (field report
    # 2026-12-05).  Regression coverage: test_redmine_non_admin and
    # test_redmine_non_admin_full_resolution in migration/tests.
    for uid in sorted(users):
        entry = users[uid]
        if entry.get("login"):
            continue
        try:
            detail, _ = rm.http.get(f"/users/{uid}.json")
        except HttpError:
            continue
        u = (detail or {}).get("user") or {}
        if u.get("login"):
            entry["login"] = u["login"]
        full_name = f"{u.get('firstname', '')} {u.get('lastname', '')}".strip()
        if full_name:
            entry["name"] = full_name
        if u.get("mail") and not entry.get("email"):
            entry["email"] = u["mail"]

    # Manual login overrides (--login ID=LOGIN): applied here, after
    # every automatic resolution step and BEFORE fill_refs pushes the
    # directory values into the embedded references — the same
    # ordering invariant as the per-user fill above (anything applied
    # later would leave journal authors with login: null).
    for uid, login in sorted(login_overrides.items()):
        entry = users.get(uid)
        if entry is None:
            print(f"  WARNING: --login given for unknown user id {uid}; ignored")
            continue
        entry["login"] = login
        print(f"  login for user #{uid} set by --login: {login}")

    def fill_refs(node) -> None:
        if isinstance(node, dict):
            if "id" in node and "login" in node and "name" in node:
                known = users.get(node.get("id"))
                if known:
                    if not node.get("login") and known.get("login"):
                        node["login"] = known["login"]
                    if known.get("name"):
                        node["name"] = known["name"]
            for value in node.values():
                fill_refs(value)
        elif isinstance(node, list):
            for value in node:
                fill_refs(value)

    fill_refs(members)
    fill_refs(issues)
    fill_refs(wiki_pages)
    unresolved = [u for u in users.values() if not u.get("login")]
    if unresolved:
        who = ", ".join(
            f"#{u['id']} ({u.get('name') or 'unknown'})" for u in unresolved
        )
        print(
            f"  WARNING: login could not be determined for {len(unresolved)} user(s): {who}. "
            "They will be imported with generated logins (imported-redmine-<id>); "
            "use an admin API key to preserve the original logins."
        )

    # ---- source enumerations (mapping reference) ----------------------------
    source_meta: dict[str, list] = {}
    for path, key_name, out_key in [
        ("/issue_statuses.json", "issue_statuses", "statuses"),
        ("/trackers.json", "trackers", "trackers"),
        ("/enumerations/issue_priorities.json", "issue_priorities", "priorities"),
        ("/enumerations/time_entry_activities.json", "time_entry_activities", "activities"),
    ]:
        try:
            data, _ = rm.http.get(path)
            source_meta[out_key] = [
                {"name": item.get("name"), "is_closed": item.get("is_closed")}
                for item in (data or {}).get(key_name) or []
            ]
        except HttpError:
            source_meta[out_key] = []

    # ---- repository mirror (explicit URL only) ------------------------------
    repo_info = None
    url = repo_urls.get(ident)
    if url:
        dest = os.path.join(args.out, "repos", f"{key}.git")
        if mirror_clone(url, dest, None):
            sanitise_remote(dest)
            repo_info = {"name": key, "mirror": f"repos/{key}.git"}
        else:
            print("  WARNING: repository not mirrored; import will register no repo")
    else:
        print("  note: no --repo-url given; repository not mirrored (Redmine API does not expose it)")

    # ---- write the export -----------------------------------------------------
    pdir = os.path.join(args.out, "projects", key)
    write_json(
        os.path.join(pdir, "project.json"),
        {
            "key": key,
            "name": project.get("name") or key,
            "description": project.get("description") or "",
            "owner": None,
            "created_at": iso_normalise(project.get("created_on") or project.get("created_at")),
            "repo": repo_info,
        },
    )
    write_json(os.path.join(pdir, "members.json"), members)
    write_json(os.path.join(pdir, "issues.json"), issues)
    write_json(os.path.join(pdir, "wiki.json"), wiki_pages)
    write_json(os.path.join(pdir, "pulls.json"), [])
    write_json(os.path.join(args.out, "users.json"), sorted(users.values(), key=lambda u: u["id"] or 0))
    write_json(os.path.join(args.out, "source_meta.json"), {"redmine": source_meta})
    write_json(
        os.path.join(args.out, "manifest.json"),
        {"format": 1, "source": "redmine", "source_url": base, "projects": [key]},
    )
    print(f"export written to {args.out} (project '{key}', users {len(users)})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
