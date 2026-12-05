"""Pluggable executors for the Okuninushi AI worker.

An executor performs the actual work for one issue inside a fresh
checkout (the current directory is *not* changed; every executor gets
the workdir path in its context). After the executor returns, the
worker commits whatever changed in the working tree, so an executor
only needs to modify files — it must not push or create branches
itself.

Context dict keys:
    workdir        path of the checkout (str)
    issue          the issue as returned by the REST API (dict)
    project_key    project key (str)
    repo           repository name (str)
    branch         the working branch name, e.g. "ai/issue-3" (str)
    issue_file     path to a JSON file holding the full issue (str)
    config         the whole worker config (dict)
    follow_up      True when this run answers a "request changes"
                   review on the existing branch (bool)
    review_comments  the change-request comments to address, oldest
                   first (list of API comment dicts); empty unless
                   follow_up is True
    pr             the pull request dict when follow_up is True,
                   else None

Two implementations ship here:

* ``DemoExecutor`` — no LLM involved. Writes a small markdown file
  describing the issue, purely so the whole pipeline
  (clone -> branch -> commit -> push -> PR -> comment -> time entry)
  can be verified end to end.
* ``CommandExecutor`` — runs an external command (an LLM CLI, a
  script, ...) in the workdir. The issue is handed over through
  environment variables (``OKUNINUSHI_ISSUE_ID``, ``OKUNINUSHI_ISSUE_NUMBER``,
  ``OKUNINUSHI_ISSUE_SUBJECT``, ``OKUNINUSHI_ISSUE_FILE``, ``OKUNINUSHI_PROJECT_KEY``,
  ``OKUNINUSHI_REPO``, ``OKUNINUSHI_BRANCH``, ``OKUNINUSHI_WORKDIR``) and the
  command arguments may use the placeholders ``{number}``,
  ``{subject}`` and ``{workdir}``. On a follow-up run,
  ``OKUNINUSHI_FOLLOW_UP=1``, ``OKUNINUSHI_PR_NUMBER`` and
  ``OKUNINUSHI_REVIEW_COMMENTS`` (the change-request texts) are also set.
"""

from __future__ import annotations

import os
import subprocess


class ExecutorError(Exception):
    """Raised when an executor cannot complete its work."""


class DemoExecutor:
    name = "demo"

    def execute(self, ctx: dict) -> None:
        issue = ctx["issue"]
        number = issue["number"]
        folder = os.path.join(ctx["workdir"], "ai-work")
        os.makedirs(folder, exist_ok=True)
        path = os.path.join(folder, f"issue-{number}.md")
        if ctx.get("follow_up"):
            self._follow_up(ctx, path)
            return
        description = (issue.get("description") or "").strip()
        lines = [
            f"# Issue #{number}: {issue.get('subject', '')}",
            "",
            f"- Project: {ctx['project_key']}",
            f"- Repository: {ctx['repo']}",
            f"- Branch: {ctx['branch']}",
            f"- Tracker: {issue.get('tracker') or '-'}",
            f"- Priority: {issue.get('priority_label') or '-'}",
            "",
            "## Description",
            "",
            description if description else "(no description)",
            "",
            "_Produced by the Okuninushi AI worker demo executor._",
            "",
        ]
        with open(path, "w", encoding="utf-8") as fh:
            fh.write("\n".join(lines))

    def _follow_up(self, ctx: dict, path: str) -> None:
        """Append a follow-up section answering the review comments.

        The round number counts the sections already present, so
        every follow-up round changes the file (the worker treats a
        no-change run as "nothing to push").
        """
        existing = ""
        if os.path.exists(path):
            with open(path, encoding="utf-8") as fh:
                existing = fh.read()
        round_no = existing.count("## Follow-up round") + 1
        lines = [f"## Follow-up round {round_no}", "", "Review feedback addressed:"]
        comments = ctx.get("review_comments") or []
        if comments:
            for c in comments:
                body = (c.get("body") or "").strip()
                first = body.splitlines()[0] if body else "(no text)"
                lines.append(f"- {c.get('user', '?')}: {first}")
        else:
            lines.append("- (no comment text)")
        lines += ["", "_Follow-up by the Okuninushi AI worker demo executor._", ""]
        with open(path, "a", encoding="utf-8") as fh:
            fh.write("\n".join(lines))


class CommandExecutor:
    name = "command"

    def __init__(self, command: list, timeout_secs: int = 1800):
        if not command:
            raise ExecutorError("command executor: empty command")
        self.command = command
        self.timeout_secs = timeout_secs

    def execute(self, ctx: dict) -> None:
        issue = ctx["issue"]
        args = []
        for part in self.command:
            args.append(
                part.replace("{number}", str(issue["number"]))
                .replace("{subject}", str(issue.get("subject", "")))
                .replace("{workdir}", ctx["workdir"])
            )
        review_text = "\n\n".join(
            (c.get("body") or "") for c in (ctx.get("review_comments") or [])
        )
        pr = ctx.get("pr") or {}
        env = dict(os.environ)
        env.update(
            {
                "OKUNINUSHI_ISSUE_ID": str(issue["id"]),
                "OKUNINUSHI_ISSUE_NUMBER": str(issue["number"]),
                "OKUNINUSHI_ISSUE_SUBJECT": str(issue.get("subject", "")),
                "OKUNINUSHI_ISSUE_FILE": ctx["issue_file"],
                "OKUNINUSHI_PROJECT_KEY": ctx["project_key"],
                "OKUNINUSHI_REPO": ctx["repo"],
                "OKUNINUSHI_BRANCH": ctx["branch"],
                "OKUNINUSHI_WORKDIR": ctx["workdir"],
                "OKUNINUSHI_FOLLOW_UP": "1" if ctx.get("follow_up") else "0",
                "OKUNINUSHI_PR_NUMBER": str(pr.get("number", "")),
                "OKUNINUSHI_REVIEW_COMMENTS": review_text,
            }
        )
        try:
            proc = subprocess.run(
                args,
                cwd=ctx["workdir"],
                env=env,
                timeout=self.timeout_secs,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
            )
        except subprocess.TimeoutExpired:
            raise ExecutorError(
                f"command executor timed out after {self.timeout_secs}s"
            )
        except OSError as exc:
            raise ExecutorError(f"command executor failed to start: {exc}")
        if proc.returncode != 0:
            tail = (proc.stdout or "")[-2000:]
            raise ExecutorError(
                f"command executor exited with {proc.returncode}:\n{tail}"
            )


def build_executor(cfg: dict):
    """Create an executor from the `executor` section of the config."""
    kind = (cfg or {}).get("type", "demo")
    if kind == "demo":
        return DemoExecutor()
    if kind == "command":
        return CommandExecutor(
            cfg.get("command") or [],
            timeout_secs=int(cfg.get("timeout_secs", 1800)),
        )
    raise ExecutorError(f"unknown executor type: {kind!r}")
