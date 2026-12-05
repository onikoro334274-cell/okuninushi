#!/usr/bin/env python3
"""Extract redmine_knowledgebase plugin data into the migration export.

The knowledgebase plugin (alexbevi/redmine_knowledgebase) has no usable
REST API for articles, so this script reads the plugin's tables out of
a Redmine database dump (pg_dump / mysqldump) or a directory of
per-table CSV files:

    python3 fetch_redmine_kb.py --out EXPORT_DIR --dump redmine.sql
    python3 fetch_redmine_kb.py --out EXPORT_DIR --csv-dir ./csv

Tables read: kb_categories, kb_articles, kb_article_versions, tags,
taggings, plus projects (id -> identifier) and users (id -> login/name)
from the same dump for reference resolution.

Output (intermediate format, see docs/migration.md):
    EXPORT_DIR/projects/<identifier>/kb.json   per project
    EXPORT_DIR/kb_global.json                   articles whose project
                                                cannot be determined
    EXPORT_DIR/users.json                       merged (authors added)

The destination is Okuninushi's dedicated knowledge-base feature
(not the Wiki): mikazuchi-import imports kb.json into the KB tables
(categories, articles, article versions), as described in
docs/migration.md.  Tags are preserved in the intermediate format
only; the importer does not import them.

Schema reference (verified against the plugin repository, 2026-12):
  kb_categories: id, title, description, parent_id, project_id,
                 lft/rgt (nested set), created_at, updated_at
  kb_articles:   id, category_id, project_id (added 2013; may be
                 absent in old dumps -> derived from the category),
                 title, summary, content, author_id, updater_id,
                 version, version_comments, comments_count, timestamps
  kb_article_versions: kb_article_id, version, title, summary,
                 content, author_id, updater_id, comments, timestamps
                 (acts_as_versioned; newest row == current version)
  tags/taggings: Redmine core taggable tables (context on taggings)
"""

from __future__ import annotations

import argparse
import json
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import dumpparse  # noqa: E402
from fetch_common import iso_normalise, write_json  # noqa: E402

WANTED = {
    "kb_categories",
    "kb_articles",
    "kb_article_versions",
    "tags",
    "taggings",
    "projects",
    "users",
}


def as_int(value):
    try:
        return int(value)
    except (TypeError, ValueError):
        return None


def user_ref_from(users_by_id: dict, uid) -> dict | None:
    uid = as_int(uid)
    if uid is None:
        return None
    u = users_by_id.get(uid)
    if not u:
        return {"id": uid, "login": None, "name": None}
    name = " ".join(
        part for part in [u.get("firstname"), u.get("lastname")] if part
    ).strip()
    return {"id": uid, "login": u.get("login"), "name": name or u.get("login")}


def build(source: str) -> tuple[dict[str, dict], dict, list[dict]]:
    """Return (per-project kb payloads, global payload, user refs)."""
    tables = dumpparse.read_tables(source, WANTED)
    projects_by_id = {
        as_int(p.get("id")): p.get("identifier")
        for p in tables.get("projects", [])
        if as_int(p.get("id")) is not None
    }
    users_by_id = {
        as_int(u.get("id")): u for u in tables.get("users", []) if as_int(u.get("id")) is not None
    }

    tags_by_id = {as_int(t.get("id")): t.get("name") for t in tables.get("tags", [])}
    tags_for_article: dict[int, list[str]] = {}
    for tg in tables.get("taggings", []):
        if tg.get("taggable_type") != "KbArticle":
            continue
        aid = as_int(tg.get("taggable_id"))
        name = tags_by_id.get(as_int(tg.get("tag_id")))
        if aid is not None and name:
            tags_for_article.setdefault(aid, []).append(name)

    versions_for_article: dict[int, list[dict]] = {}
    for v in tables.get("kb_article_versions", []):
        aid = as_int(v.get("kb_article_id"))
        if aid is None:
            continue
        versions_for_article.setdefault(aid, []).append(
            {
                "version": as_int(v.get("version")),
                "title": v.get("title"),
                "summary": v.get("summary"),
                "content": v.get("content"),
                "author": user_ref_from(users_by_id, v.get("author_id")),
                "updater": user_ref_from(users_by_id, v.get("updater_id")),
                "comment": v.get("comments") or v.get("version_comments") or "",
                "created_at": iso_normalise(v.get("created_at")),
                "updated_at": iso_normalise(v.get("updated_at")),
            }
        )
    for versions in versions_for_article.values():
        versions.sort(key=lambda item: item["version"] or 0)

    categories = []
    cat_project: dict[int, int | None] = {}
    for c in tables.get("kb_categories", []):
        cid = as_int(c.get("id"))
        if cid is None:
            continue
        cat_project[cid] = as_int(c.get("project_id"))
        categories.append(
            {
                "id": cid,
                "title": c.get("title"),
                "description": c.get("description"),
                "parent_id": as_int(c.get("parent_id")),
                "project_id": as_int(c.get("project_id")),
                "lft": as_int(c.get("lft")),
                "rgt": as_int(c.get("rgt")),
                "created_at": iso_normalise(c.get("created_at")),
                "updated_at": iso_normalise(c.get("updated_at")),
            }
        )

    articles = []
    for a in tables.get("kb_articles", []):
        aid = as_int(a.get("id"))
        if aid is None:
            continue
        project_id = as_int(a.get("project_id"))
        if project_id is None:
            project_id = cat_project.get(as_int(a.get("category_id")))
        articles.append(
            {
                "id": aid,
                "title": a.get("title"),
                "summary": a.get("summary"),
                "content": a.get("content"),
                "category_id": as_int(a.get("category_id")),
                "project_id": project_id,
                "author": user_ref_from(users_by_id, a.get("author_id")),
                "updater": user_ref_from(users_by_id, a.get("updater_id")),
                "version": as_int(a.get("version")),
                "version_comment": a.get("version_comments") or "",
                "tags": sorted(tags_for_article.get(aid, [])),
                "created_at": iso_normalise(a.get("created_at")),
                "updated_at": iso_normalise(a.get("updated_at")),
                "versions": versions_for_article.get(aid, []),
            }
        )

    per_project: dict[str, dict] = {}
    global_payload = {"categories": [], "articles": []}
    for cat in categories:
        ident = projects_by_id.get(cat["project_id"])
        bucket = (
            per_project.setdefault(ident, {"categories": [], "articles": []})
            if ident
            else global_payload
        )
        bucket["categories"].append(cat)
    for art in articles:
        ident = projects_by_id.get(art["project_id"])
        bucket = per_project.get(ident) if ident else None
        (bucket if bucket is not None else global_payload)["articles"].append(art)

    user_refs: dict[int, dict] = {}
    for art in articles:
        for ref in (art.get("author"), art.get("updater")):
            if ref and ref.get("id") is not None:
                user_refs[ref["id"]] = {
                    "id": ref["id"],
                    "login": ref.get("login"),
                    "name": ref.get("name"),
                    "email": None,
                }
    return per_project, global_payload, sorted(user_refs.values(), key=lambda u: u["id"])


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--out", required=True, help="export directory")
    src = ap.add_mutually_exclusive_group(required=True)
    src.add_argument("--dump", help="pg_dump / mysqldump file of the Redmine database")
    src.add_argument("--csv-dir", help="directory with kb_*.csv / tags.csv / taggings.csv")
    args = ap.parse_args()

    per_project, global_payload, user_refs = build(args.dump or args.csv_dir)
    for ident, payload in sorted(per_project.items()):
        write_json(os.path.join(args.out, "projects", ident, "kb.json"), payload)
        print(
            f"  {ident}: {len(payload['categories'])} categories, "
            f"{len(payload['articles'])} articles"
        )
    if global_payload["categories"] or global_payload["articles"]:
        write_json(os.path.join(args.out, "kb_global.json"), global_payload)
        print(
            f"  (no project): {len(global_payload['categories'])} categories, "
            f"{len(global_payload['articles'])} articles -> kb_global.json"
        )
    if user_refs:
        users_path = os.path.join(args.out, "users.json")
        existing = []
        if os.path.exists(users_path):
            with open(users_path, "r", encoding="utf-8") as fh:
                existing = json.load(fh)
        known = {u.get("id") for u in existing}
        merged = existing + [u for u in user_refs if u["id"] not in known]
        write_json(users_path, merged)
    print(f"KB extraction written to {args.out}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
