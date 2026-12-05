#!/usr/bin/env python3
"""Okuninushi AI worker (DESIGN.md 5.7).

Polls Okuninushi for issues assigned to the AI account, works on each in a
fresh clone on an `ai/issue-<number>` branch, pushes the branch, opens
a pull request through the REST API, reports back on the issue
(progress comment + status move to "in review") and logs the measured
work time as a time entry. When a reviewer requests changes on the
worker's open PR, the next cycle does a follow-up round on the same
branch (disable with "follow_up_reviews": false). Standard library
only.

Usage:
    python3 worker.py --config config.json [--once]

The worker talks to Okuninushi exclusively through the REST API and the
git smart-HTTP transport, with the AI account's API token — the same
surface a human would use, so every server-side permission check and
safety rail (no merging, no pushes to the default branch) applies.
"""

from __future__ import annotations

import argparse
import base64
import json
import math
import os
import shutil
import subprocess
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

from executors import ExecutorError, build_executor


def log(msg: str) -> None:
    ts = time.strftime("%Y-%m-%d %H:%M:%S")
    print(f"[{ts}] {msg}", flush=True)


# ---------------------------------------------------------------- API

class ApiError(Exception):
    def __init__(self, status: int, body: str):
        super().__init__(f"HTTP {status}: {body[:300]}")
        self.status = status
        self.body = body


class Api:
    def __init__(self, base: str, token: str):
        self.base = base.rstrip("/")
        self.token = token

    def request(self, method: str, path: str, payload: dict | None = None):
        url = self.base + path
        data = None
        headers = {"Authorization": f"Bearer {self.token}"}
        if payload is not None:
            data = json.dumps(payload).encode("utf-8")
            headers["Content-Type"] = "application/json"
        req = urllib.request.Request(url, data=data, headers=headers, method=method)
        try:
            with urllib.request.urlopen(req, timeout=60) as resp:
                raw = resp.read().decode("utf-8")
        except urllib.error.HTTPError as exc:
            raise ApiError(exc.code, exc.read().decode("utf-8", "replace"))
        except urllib.error.URLError as exc:
            raise ApiError(0, str(exc))
        return json.loads(raw) if raw.strip() else {}

    def get(self, path: str):
        return self.request("GET", path)

    def post(self, path: str, payload: dict):
        return self.request("POST", path, payload)

    def patch(self, path: str, payload: dict):
        return self.request("PATCH", path, payload)


# ---------------------------------------------------------------- git

class GitError(Exception):
    pass


def git(args: list, cwd: str | None = None, timeout: int = 600) -> str:
    proc = subprocess.run(
        ["git"] + args,
        cwd=cwd,
        timeout=timeout,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    if proc.returncode != 0:
        raise GitError(f"git {' '.join(args[:3])}... failed: {proc.stderr.strip()[:500]}")
    return proc.stdout


# ---------------------------------------------------------------- worker

DEFAULT_STATUSES = {"todo": "新規", "in_progress": "進行中", "review": "レビュー中"}


class Worker:
    def __init__(self, cfg: dict):
        self.cfg = cfg
        self.api = Api(cfg["api_base"], cfg["token"])
        self.login = cfg["user_login"]
        self.work_dir = os.path.abspath(cfg.get("work_dir", "./ai-work"))
        self.max_commits = int(cfg.get("max_commits_per_issue", 20))
        # Follow-up commits after a "request changes" review are on
        # by default; set "follow_up_reviews": false to disable.
        self.follow_up = bool(cfg.get("follow_up_reviews", True))
        self.statuses = dict(DEFAULT_STATUSES)
        self.statuses.update(cfg.get("statuses") or {})
        self.executor = build_executor(cfg.get("executor") or {"type": "demo"})
        self.git_name = cfg.get("git_user_name") or self.login
        self.git_email = cfg.get("git_user_email") or f"{self.login}@okuninushi.local"

    # -- helpers ----------------------------------------------------

    def clone_url(self, project_key: str, repo: str) -> str:
        parts = urllib.parse.urlsplit(self.api.base)
        cred = urllib.parse.quote(self.login, safe="")
        token = urllib.parse.quote(self.cfg["token"], safe="")
        netloc = f"{cred}:{token}@{parts.netloc}"
        path = f"{parts.path.rstrip('/')}/{project_key}/{repo}.git"
        return urllib.parse.urlunsplit((parts.scheme, netloc, path, "", ""))

    def issue_comment(self, issue_id: int, body: str) -> None:
        try:
            self.api.post(f"/api/v1/issues/{issue_id}/comments", {"body": body})
        except ApiError as exc:
            log(f"  warning: could not comment on issue {issue_id}: {exc}")

    def set_status(self, issue: dict, status_name: str) -> None:
        self.api.patch(
            f"/api/v1/issues/{issue['id']}", {"status_name": status_name}
        )

    # -- main cycle ---------------------------------------------------

    def run_cycle(self) -> None:
        for target in self.cfg.get("targets") or []:
            try:
                self.poll_target(target)
            except (ApiError, GitError) as exc:
                log(f"target {target}: failed: {exc}")

    def poll_target(self, target: dict) -> None:
        project_key = target["project_key"]
        repo_name = target["repo"]
        repos = self.api.get(
            f"/api/v1/projects/{urllib.parse.quote(project_key)}/repos"
        ).get("repositories", [])
        repo = next((r for r in repos if r["name"] == repo_name), None)
        if repo is None:
            log(f"{project_key}: repository {repo_name!r} not found, skipping")
            return
        issues = self.api.get(
            f"/api/v1/projects/{urllib.parse.quote(project_key)}/issues?assignee=me"
        ).get("issues", [])
        todo = self.statuses["todo"]
        pending = [i for i in issues if i.get("status") == todo]
        if pending:
            log(f"{project_key}/{repo_name}: {len(pending)} issue(s) to work on")
        for issue in pending:
            self.work_on_issue(project_key, repo, issue)
        if self.follow_up:
            self.poll_followups(project_key, repo, issues)

    # -- follow-up commits after a change request --------------------

    def poll_followups(self, project_key: str, repo: dict, issues: list) -> None:
        """React to the latest review verdict on this worker's open PRs.

        For every open PR whose source branch is one of this worker's
        `ai/issue-<n>` branches, look at the newest review (approve /
        request_changes) written by someone else. When it is a change
        request the branch tip predates, do a follow-up round: clone
        the branch, let the executor address the feedback (it receives
        the review comments in its context), commit and push to the
        SAME branch, then report on the PR and the issue.
        """
        pulls = self.api.get(
            f"/api/v1/repos/{repo['id']}/pulls?status=open"
        ).get("pull_requests", [])
        by_number = {i.get("number"): i for i in issues}
        for pr in pulls:
            branch = pr.get("source_branch") or ""
            if not branch.startswith("ai/issue-"):
                continue
            try:
                number = int(branch[len("ai/issue-"):])
            except ValueError:
                continue
            issue = by_number.get(number)
            if issue is None:
                continue
            label = f"{project_key}#{number}"
            detail = self.api.get(f"/api/v1/pulls/{pr['id']}")
            comments = detail.get("comments") or []
            reviews = [
                c
                for c in comments
                if c.get("kind") in ("approve", "request_changes")
                and c.get("user") != self.login
            ]
            if not reviews:
                continue
            latest = max(reviews, key=lambda c: c.get("created_at", 0))
            if latest.get("kind") != "request_changes":
                continue
            # Already reported on this review? The follow-up report
            # comment (posted right after the push, or when no change
            # could be made) marks the review as addressed. This is
            # checked in addition to the branch-tip timestamp inside
            # do_followup, because timestamps have one-second
            # resolution and a fast follow-up can land in the same
            # second as the review itself.
            addressed = any(
                c.get("user") == self.login
                and c.get("kind") == "comment"
                and (c.get("body") or "").startswith("AI worker:")
                and c.get("created_at", 0) >= latest.get("created_at", 0)
                for c in comments
            )
            if addressed:
                continue
            # Only the change requests at or before the latest verdict
            # are this round's input.
            round_comments = [
                c
                for c in comments
                if c.get("kind") == "request_changes"
                and c.get("user") != self.login
                and c.get("created_at", 0) <= latest.get("created_at", 0)
            ]
            try:
                self.do_followup(
                    project_key, repo, issue, pr, round_comments, latest
                )
            except (ApiError, GitError, ExecutorError, subprocess.TimeoutExpired) as exc:
                log(f"{label}: follow-up failed: {exc}")
                self.issue_comment(
                    issue["id"],
                    f"AI worker: 変更依頼への対応に失敗しました。\n\n```\n{exc}\n```",
                )

    def do_followup(
        self,
        project_key: str,
        repo: dict,
        issue: dict,
        pr: dict,
        review_comments: list,
        latest_review: dict,
    ) -> None:
        number = issue["number"]
        branch = pr["source_branch"]
        label = f"{project_key}#{number}"
        started = time.time()
        workdir = os.path.join(
            self.work_dir, f"{project_key}-{repo['name']}-issue-{number}-followup"
        )
        if os.path.exists(workdir):
            shutil.rmtree(workdir)
        os.makedirs(self.work_dir, exist_ok=True)
        git(
            [
                "clone",
                "--branch",
                branch,
                self.clone_url(project_key, repo["name"]),
                workdir,
            ]
        )
        # Already addressed? A branch tip newer than the review means
        # a follow-up commit (ours or someone else's) already reacted.
        tip_ts = int(
            git(["log", "-1", "--format=%ct", "HEAD"], cwd=workdir).strip() or "0"
        )
        if tip_ts > int(latest_review.get("created_at", 0)):
            log(f"{label}: PR #{pr['number']} change request already addressed, skipping")
            return
        log(f"{label}: follow-up for PR #{pr['number']} (change request)")

        issue_file = os.path.join(workdir, ".okuninushi-issue.json")
        with open(issue_file, "w", encoding="utf-8") as fh:
            json.dump(issue, fh, ensure_ascii=False, indent=2)
        ctx = {
            "workdir": workdir,
            "issue": issue,
            "project_key": project_key,
            "repo": repo["name"],
            "branch": branch,
            "issue_file": issue_file,
            "config": self.cfg,
            "follow_up": True,
            "review_comments": review_comments,
            "pr": pr,
        }
        self.executor.execute(ctx)
        if os.path.exists(issue_file):
            os.remove(issue_file)

        git(["add", "-A"], cwd=workdir)
        dirty = git(["status", "--porcelain"], cwd=workdir).strip()
        if not dirty:
            note = (
                "AI worker: 変更依頼を確認しましたが、追加の変更は"
                "生まれませんでした。内容をご確認ください。"
            )
            try:
                self.api.post(f"/api/v1/pulls/{pr['id']}/comments", {"body": note})
            except ApiError as exc:
                log(f"{label}: could not comment on PR: {exc}")
            self.issue_comment(issue["id"], note)
            return
        message = (
            f"Address review feedback for issue #{number}\n\n"
            f"Follow-up to the change request on PR #{pr['number']}.\n\n"
            f"Refs #{number}\n"
        )
        git(
            [
                "-c",
                f"user.name={self.git_name}",
                "-c",
                f"user.email={self.git_email}",
                "commit",
                "-m",
                message,
            ],
            cwd=workdir,
        )
        # The follow-up clone checks out the PR branch, so the
        # default branch only exists as a remote-tracking ref here.
        base_ref = f"origin/{repo['default_branch']}"
        total = int(
            git(
                ["rev-list", "--count", f"{base_ref}..HEAD"],
                cwd=workdir,
            ).strip()
            or "0"
        )
        if total > self.max_commits:
            self.issue_comment(
                issue["id"],
                f"AI worker: ブランチのコミット数が上限（{self.max_commits}件）を"
                "超えるため、フォローアップの push を中止しました。",
            )
            return
        git(["push", "origin", branch], cwd=workdir)

        note = (
            f"AI worker: 変更依頼に対応する追加コミットを `{branch}` に "
            "push しました。再レビューをお願いします。"
        )
        try:
            self.api.post(f"/api/v1/pulls/{pr['id']}/comments", {"body": note})
        except ApiError as exc:
            log(f"{label}: could not comment on PR: {exc}")
        stats = self.diff_stats(workdir, base_ref)
        if stats:
            try:
                self.api.post(f"/api/v1/pulls/{pr['id']}/comments", {"body": stats})
            except ApiError as exc:
                log(f"{label}: could not post diff stats: {exc}")
        self.issue_comment(
            issue["id"],
            f"AI worker: プルリクエスト #{pr['number']} の変更依頼に対応し、"
            "追加コミットを push しました。再レビューをお願いします。",
        )
        elapsed = time.time() - started
        hours = max(0.25, math.ceil(elapsed / 3600.0 * 4) / 4.0)
        try:
            self.api.post(
                f"/api/v1/issues/{issue['id']}/time_entries",
                {
                    "spent_on": time.strftime("%Y-%m-%d"),
                    "hours": hours,
                    "activity": "開発",
                    "comment": f"AI worker: follow-up for issue #{number} "
                    f"(PR #{pr['number']} change request)",
                },
            )
        except ApiError as exc:
            log(f"{label}: could not log time: {exc}")
        log(f"{label}: follow-up pushed to {branch} ({elapsed:.0f}s)")

    # -- one issue ----------------------------------------------------

    def work_on_issue(self, project_key: str, repo: dict, issue: dict) -> None:
        number = issue["number"]
        branch = f"ai/issue-{number}"
        label = f"{project_key}#{number}"
        started = time.time()
        log(f"{label}: starting on branch {branch}")

        # Never start twice: an open PR for this branch means the work
        # is already waiting for review.
        pulls = self.api.get(
            f"/api/v1/repos/{repo['id']}/pulls?status=open"
        ).get("pull_requests", [])
        if any(p.get("source_branch") == branch for p in pulls):
            log(f"{label}: open PR already exists for {branch}, skipping")
            return

        # Claim the issue so the next poll does not pick it up again.
        try:
            self.set_status(issue, self.statuses["in_progress"])
        except ApiError as exc:
            log(f"{label}: could not claim issue: {exc}")
            return

        workdir = os.path.join(
            self.work_dir, f"{project_key}-{repo['name']}-issue-{number}"
        )
        try:
            pr = self.do_work(project_key, repo, issue, branch, workdir)
        except (ApiError, GitError, ExecutorError, subprocess.TimeoutExpired) as exc:
            log(f"{label}: failed: {exc}")
            self.issue_comment(
                issue["id"],
                f"AI worker: 作業に失敗しました。\n\n```\n{exc}\n```",
            )
            return
        if pr is None:
            return  # do_work already reported why there is no PR

        # Diff statistics as a first (automatic) review comment.
        stats = self.diff_stats(workdir, repo["default_branch"])
        if stats:
            try:
                self.api.post(
                    f"/api/v1/pulls/{pr['id']}/comments", {"body": stats}
                )
            except ApiError as exc:
                log(f"{label}: could not post diff stats: {exc}")

        self.issue_comment(
            issue["id"],
            f"AI worker: 作業が完了しました。プルリクエスト #{pr['number']} "
            f"（{branch} → {repo['default_branch']}）を作成しました。"
            "レビューをお願いします。",
        )
        try:
            self.set_status(issue, self.statuses["review"])
        except ApiError as exc:
            log(f"{label}: could not move to review status: {exc}")

        elapsed = time.time() - started
        hours = max(0.25, math.ceil(elapsed / 3600.0 * 4) / 4.0)
        try:
            self.api.post(
                f"/api/v1/issues/{issue['id']}/time_entries",
                {
                    "spent_on": time.strftime("%Y-%m-%d"),
                    "hours": hours,
                    "activity": "開発",
                    "comment": f"AI worker: issue #{number} "
                    f"(branch {branch}, PR #{pr['number']})",
                },
            )
        except ApiError as exc:
            log(f"{label}: could not log time: {exc}")
        log(f"{label}: done, PR #{pr['number']} opened ({elapsed:.0f}s)")

    def do_work(
        self, project_key: str, repo: dict, issue: dict, branch: str, workdir: str
    ) -> dict | None:
        """Clone, branch, execute, commit, push, open the PR.

        Returns the created PR dict, or None when no PR could be made
        (the reason has already been reported on the issue).
        """
        number = issue["number"]
        if os.path.exists(workdir):
            shutil.rmtree(workdir)
        os.makedirs(self.work_dir, exist_ok=True)
        git(
            [
                "clone",
                "--branch",
                repo["default_branch"],
                self.clone_url(project_key, repo["name"]),
                workdir,
            ]
        )
        git(["checkout", "-b", branch], cwd=workdir)

        issue_file = os.path.join(workdir, ".okuninushi-issue.json")
        with open(issue_file, "w", encoding="utf-8") as fh:
            json.dump(issue, fh, ensure_ascii=False, indent=2)
        ctx = {
            "workdir": workdir,
            "issue": issue,
            "project_key": project_key,
            "repo": repo["name"],
            "branch": branch,
            "issue_file": issue_file,
            "config": self.cfg,
            "follow_up": False,
            "review_comments": [],
            "pr": None,
        }
        self.executor.execute(ctx)
        if os.path.exists(issue_file):
            os.remove(issue_file)

        git(["add", "-A"], cwd=workdir)
        dirty = git(["status", "--porcelain"], cwd=workdir).strip()
        if dirty:
            subject = issue.get("subject", "").strip() or f"Issue #{number}"
            message = f"{subject}\n\nAI worker change for issue #{number}.\n\nRefs #{number}\n"
            git(
                [
                    "-c",
                    f"user.name={self.git_name}",
                    "-c",
                    f"user.email={self.git_email}",
                    "commit",
                    "-m",
                    message,
                ],
                cwd=workdir,
            )
        count = int(
            git(
                ["rev-list", "--count", f"{repo['default_branch']}..HEAD"],
                cwd=workdir,
            ).strip()
            or "0"
        )
        if count == 0:
            self.issue_comment(
                issue["id"],
                "AI worker: 作業を実行しましたが、変更がありませんでした。"
                "プルリクエストは作成していません。",
            )
            return None
        if count > self.max_commits:
            self.issue_comment(
                issue["id"],
                f"AI worker: コミット数が上限（{self.max_commits}件）を"
                f"超えたため（{count}件）、pushとプルリクエスト作成を中止しました。",
            )
            return None
        git(["push", "origin", branch], cwd=workdir)

        body = (
            f"AI worker pull request for issue #{number}.\n\n"
            f"Refs #{number}\n"
        )
        pr = self.api.post(
            f"/api/v1/repos/{repo['id']}/pulls",
            {
                "source_branch": branch,
                "target_branch": repo["default_branch"],
                "title": issue.get("subject", "") or f"Issue #{number}",
                "body": body,
            },
        )
        return pr

    def diff_stats(self, workdir: str, base_branch: str) -> str:
        """A compact diff summary, posted as the PR's first review
        comment. Kept executor-independent; a smarter reviewer can be
        plugged in where this string is produced."""
        try:
            out = git(
                ["diff", "--numstat", f"{base_branch}...HEAD"], cwd=workdir
            )
        except GitError:
            return ""
        files = []
        add_total = del_total = 0
        for line in out.splitlines():
            parts = line.split("\t")
            if len(parts) != 3:
                continue
            add_s, del_s, path = parts
            add_n = int(add_s) if add_s.isdigit() else 0
            del_n = int(del_s) if del_s.isdigit() else 0
            add_total += add_n
            del_total += del_n
            files.append((path, add_s, del_s))
        if not files:
            return ""
        lines = [
            "AI review (diff summary):",
            "",
            f"- Files changed: {len(files)}",
            f"- Insertions: +{add_total}",
            f"- Deletions: -{del_total}",
            "",
        ]
        for path, a, d in files[:50]:
            lines.append(f"- `{path}` (+{a} / -{d})")
        if len(files) > 50:
            lines.append(f"- … and {len(files) - 50} more files")
        return "\n".join(lines)


# ---------------------------------------------------------------- main

def load_config(path: str) -> dict:
    with open(path, encoding="utf-8") as fh:
        cfg = json.load(fh)
    for key in ("api_base", "user_login", "token"):
        if not cfg.get(key):
            raise SystemExit(f"config: missing required key {key!r}")
    return cfg


def main(argv: list) -> int:
    parser = argparse.ArgumentParser(description="Okuninushi AI worker")
    parser.add_argument("--config", default="config.json", help="config JSON path")
    parser.add_argument(
        "--once", action="store_true", help="run a single poll cycle and exit"
    )
    args = parser.parse_args(argv)

    cfg = load_config(args.config)
    worker = Worker(cfg)
    interval = int(cfg.get("poll_interval_secs", 60))
    log(
        f"AI worker starting (user={worker.login}, "
        f"executor={worker.executor.name}, targets={len(cfg.get('targets') or [])})"
    )
    while True:
        try:
            worker.run_cycle()
        except Exception as exc:  # keep the daemon alive on surprises
            log(f"cycle failed: {exc!r}")
        if args.once:
            return 0
        time.sleep(interval)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
