# Okuninushi CI runner

A standalone CI runner for Okuninushi (DESIGN.md 5.10), modeled on
GitLab Runner: it lives on a separate machine, polls the Okuninushi
instance for jobs, and executes them there. Copy this whole
directory to the machine that should run CI — nothing else from
the Okuninushi tree is needed.

Requirements: Python 3 (standard library only) and `git` on PATH.

If the instance is reached through an HTTP proxy, set the usual
`http_proxy` / `https_proxy` environment variables for the runner
process: its API client honors them, and they are passed through to
the `git clone` it performs (job scripts themselves run with a
minimal environment without them).

## Setup

1. On the Okuninushi instance, a **site admin** opens **CIランナー**
   (`/admin/runners`), creates a runner, and copies the token.
   The token is shown **exactly once**; if it is lost, delete the
   runner and create a new one.
2. Copy `config.example.json` to `runner.json` and fill in:
   - `api_base`: the instance URL runners can reach
     (e.g. `https://okuninushi.example.ts.net` for a
     Tailscale-only instance, or `http://<tailnet-ip>:8090` inside
     the tailnet).
   - `token`: the token from step 1.
   - `name`: shown in the admin page's runner list.
   - `work_dir`: scratch space for checkouts (created if missing).
   - `concurrency`: parallel jobs on this machine (1–4).
   - `local_repos_dir`: leave `null`. Only when the runner shares
     the server's filesystem, point it at the server's `repos`
     directory to clone from local paths instead of HTTP.
   - `keep_failed_workdir`: keep a failed job's checkout for
     debugging (default false).
   
   Instead of the file, `OKUNINUSHI_CI_API_BASE` and `OKUNINUSHI_CI_TOKEN`
   environment variables can supply the two connection values.
3. Run it:

   ```sh
   python3 runner.py runner.json
   ```

   The runner polls every `poll_interval_secs` (default 5) and
   needs no inbound ports.

## Running as a service (systemd)

```sh
sudo useradd --system --create-home okuninushi-ci
sudo mkdir -p /opt/hayatama-runner
sudo cp runner.py config.example.json /opt/hayatama-runner/
sudo cp runner.json /opt/hayatama-runner/   # your filled-in config
sudo cp hayatama-runner.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now hayatama-runner
journalctl -u hayatama-runner -f
```

## Security

- CI runs **arbitrary shell code** written by anyone who can push
  a `.okuninushi-ci.yml`. Treat the runner host as disposable: use a
  dedicated OS user (never root, never a user that can read the
  Okuninushi server's data directory), ideally a separate machine or VM.
- The runner token can only claim jobs, upload logs for its own
  jobs, and clone repositories read-only. It cannot push, use the
  web UI, or call the user API. Still, store `runner.json` with
  owner-only permissions (`chmod 600`).
- Jobs may use the network (fetching dependencies is normal CI
  work). If the runner sits inside a LAN, consider egress rules —
  jobs can reach whatever the host can reach.
