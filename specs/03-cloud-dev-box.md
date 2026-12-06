# IDB Cloud Dev Box

2026-12-06 · Erich Hairston

## Revision 2026-12-06 (after review)

- Machine: a US dedicated server with 8 cores, 64 GB RAM, and NVMe, at a fixed monthly price. About $70 per month, ceiling $100. No hourly machines.
- Provider candidate: FiberState, Ryzen 5700G class. Confirm on the order page.
- Sizing rewritten for 8 cores: one or two parallel builds. Move to the 16-core class only if measured waiting for build slots shows the limit.
- Everything moves to the server. The laptop keeps an SSH client, a browser, and an off-box copy of the tracker dump.
- GitHub: only Erich pushes, with SSH agent forwarding for that moment. No GitHub key on the server. The automatic push mirror is removed.
- New "Agent fence" section: no permission prompts inside a fence. Hard rule: the gate script, `teeth/`, and `CLAUDE.md` belong to a different Unix user.
- Agents are Claude Code and Droid. The fixed "lead and review" roles are gone, pending the trial.
- No pull requests. The daily workflow ends at the gate script, not a Forgejo merge.
- Provisioning steps changed for the new user model, tool list, and restore test dependency.
- Added: `BENCHMARKS.md` must be created, worktree cleanup job, disk-space check, and a note on `forgejo-dump.timer`.
- New "Model usage" section.
- Open decisions closed or replaced.

## Goal and decision

One rented Linux server runs the agents, the builds, the tests, the benchmarks, the tracker, the runner, and the nightly job. The laptop runs SSH and a browser and nothing else, so closing the lid does not stop any work.

The price is fixed per month. Agents can run all night with no extra machine cost. Hourly machines are out for that reason.

Why one machine instead of Anthropic cloud sessions plus a separate server:

- `target/` and the compile cache stay warm. Only changed crates rebuild. Cloud sessions start from a cold container each time.
- Parallel agents share one compile cache and get dedicated cores.
- The tracker, the runner, and the agents are on one box. `factory.py` calls Forgejo at `127.0.0.1:3000`, so it works unchanged.
- The same machine is the quiet, non-burstable box the benchmark plan already calls for.

What moves to the server:

- The repository and its worktrees.
- Builds, tests, benchmarks, and the nightly job.
- The Forgejo tracker with its runner and backups.
- The agents (Claude Code and Droid, in tmux).
- Factory credentials.
- The toolchain, Java (for Elle), DuckDB, and later Postgres.

What stays on the laptop: an SSH client, a browser, and an off-box copy of the tracker dump.

## Layout

```text
                         +--------------------------------------------+
                         | Rented server (US, 8 cores, 64 GB, NVMe)   |
+-----------------+      |  +--------------------------------------+  |
| Laptop or phone | SSH  |  | Agents in tmux, no permission prompts|  |
| SSH, mosh       |----->|  | Claude Code and Droid (roles by trial)|  |
| browser         |      |  +--------------------------------------+  |
| dump copy       |      |  | Forgejo tracker, runner, backups     |  |
+-----------------+      |  | issues, nightly suite (no pull       |  |
        |                |  | requests)                            |  |
        | push (agent    |  +--------------------------------------+  |
        | forwarding,    |  | Gate script (owned by another user)  |  |
        | Erich only)    |  | gates, commit to local main, record  |  |
        v                |  +--------------------------------------+  |
+---------------+        |  | Rust build cache                     |  |
| GitHub        |        |  | fixed worktree paths, shared cache   |  |
+---------------+        |  +--------------------------------------+  |
                         |  | Benchmark lock                       |  |
                         |  | flock: benches never overlap builds  |  |
                         |  +--------------------------------------+  |
                         +--------------------------------------------+
```

Agents, the tracker, the build cache, and benchmarks all sit on the server. The server holds no GitHub key. Erich pushes from the server through his laptop's SSH agent, for the moment of the push only.

## Machine choice

Decision: a US dedicated server, billed monthly.

| Property | Choice |
| --- | --- |
| Cores | 8 |
| RAM | 64 GB |
| Disk | NVMe |
| Price | About $70 per month. Ceiling $100 per month. |
| Billing | Fixed monthly. No hourly machines. |
| Provider candidate | FiberState, Ryzen 5700G class. Confirm the exact plan and price on the order page. |

Why a dedicated server: cores are not shared, so it doubles as the benchmark machine. The fixed price lets agents run all night at no extra machine cost.

The candidate is in Salt Lake City. Expect about 50 to 60 ms from New York, which is fine for a terminal. `mosh` hides what is left. Its price was seen between $50 and $70 on comparison sites and forums on 2026-12-06. The provider's own page refuses automated readers, so Erich confirms the price there.

**Sizing rules**

- Cores: 8 cores mean one or two parallel builds. Set `CARGO_BUILD_JOBS` from cores divided by parallel units, minimum 2.
- Move up to the 16-core class only if measured waiting for build slots shows that cores are the limit. Log the wait time per build in the gate record (factory spec, Addition 7) so the measurement exists.
- RAM: 64 GB. Each `rustc` job on the workspace takes several GB at link time. Two parallel builds fit.
- Disk: NVMe, at least 500 GB. Each worktree's `target/` grows to tens of GB, and TPC-H and ClickBench data sit next to it. Old worktrees are removed by a cleanup job (see "Disk and worktree hygiene").

## Agent fence

Agents run with no permission prompts, inside a fence. The fence is what makes that safe.

- Agents run as a normal user. No sudo.
- No GitHub key is on the server.
- No personal data is on the server.
- The only credentials are the tracker token and the two agent logins (Claude Code and Droid).

**Hard rule.** The gate script, the planted-bug corpus `teeth/`, and the project instructions `CLAUDE.md` are owned by a different Unix user. The agent user cannot edit them. A needed change waits for Erich at the next milestone.

Why: the gates are only worth something if the agent being checked cannot change them.

## Provisioning steps

One script, `scripts/devbox/provision.sh`, does steps 2 through 11 so the box can be rebuilt from scratch. Run it as root once. Then work as the agent user.

- [ ] 1. Rent the machine. Ubuntu LTS, your SSH public key added at order time. Confirm provider, price, and the 8-core, 64 GB, NVMe plan on the order page.
- [ ] 2. Harden SSH: key-only login, no root login, `ufw` allows only 22 (and 60000-61000/udp for `mosh`).
- [ ] 3. Create two users. `idbagent` is a normal user with no sudo. `idbowner` owns the gate script, `teeth/`, and `CLAUDE.md`. Erich logs in as himself and uses agent forwarding for pushes.
- [ ] 4. Install `build-essential`, `clang`, `lld`, `git`, `tmux`, `mosh`, `python3`, a Java runtime (for Elle), and `duckdb` at the pinned version. Add Postgres later, at milestone 6.
- [ ] 5. Install `rustup`. The repo's `rust-toolchain.toml` pins the version on first build.
- [ ] 6. Install `sccache`; set `RUSTC_WRAPPER=sccache` and a cache size of 100 GB in `~/.cargo/config.toml`. See "Build cache".
- [ ] 7. Move Forgejo: restore the latest `forgejo-dump` from the laptop, start it under systemd on `127.0.0.1:3000`. Reach the web UI through an SSH tunnel, not a public port. This step depends on the tracker restore test (tracker task 50). Do not move the tracker until that test passes.
- [ ] 8. Register the Forgejo runner on the same box. Enable the existing `forgejo-dump.timer` and its service from `scripts/factory/backup/`. Add the nightly timer.
- [ ] 9. Install Claude Code and the Droid CLI; log in to each once as `idbagent`.
- [ ] 10. Clone `interchangedb` from the laptop's copy or from GitHub with Erich's forwarded agent. Do not add a GitHub remote with stored credentials. Do not add a push mirror. Run `cargo build --release` once to warm the cache.
- [ ] 11. Install the git hook that blocks a direct `git commit` on `main`, and install `/usr/local/bin/bench-lock` (details in the isolation section).

## Daily workflow

Start work from any device, then disconnect. Agents keep running in `tmux`.

1. Connect: `mosh erich@devbox -- tmux new -A -s idb`. From a phone, use Termius or Blink with `mosh`.
2. One `tmux` window per agent unit. Each unit works in its own `git worktree` with `CARGO_BUILD_JOBS` set to cores divided by the number of units.
3. Read results, not code: the gate records, the scorecard, and the tracker through the tunnel: `ssh -L 3000:127.0.0.1:3000 devbox`.
4. Detach with `Ctrl-b d` and close the lid. Reattach later with the same command as step 1.
5. There are no pull requests. Each change goes through the gate script, which runs the gates and makes the commit to local `main`.
6. Agents work until an agreed milestone, then stop. Erich reviews the block as results and steers.
7. Erich pushes to GitHub himself, with `ssh -A`, so the laptop's agent signs the push. The server never stores the key.

The laptop runs no builds, no tests, and no agents.

## Model usage

Claude Max 5x plan, with extra usage OFF, always. Droid (Factory) Pro plan, free for five months. Neither publishes exact limits. Both use a rolling 5-hour window and a weekly window.

When an agent hits a limit:

1. Switch the machine to work that needs no model: long test runs, benchmarks, mutation testing, the dead-test audit.
2. Wait for the window to reset, then resume.

Tasks stay small. Every result is committed or written to the tracker, so a stopped agent loses nothing. The nightly job uses no model.

Which agent does which role is decided by the Claude Code versus Droid trial (factory spec), not fixed here.

## Build cache

`sccache` needs matching absolute paths for a cache hit. This comes from the tool's documented limits. Each worktree has a different path, so the project's own crates would miss the cache, while dependency crates would hit.

Two fixes:

1. Use worktrees at a fixed set of paths and reuse them for each unit.
2. Use one shared build directory.

This must be measured on the box before it is trusted. Run the same unit in two worktrees and compare hits.

## Benchmark isolation, backups, and security

**Benchmark isolation.** A benchmark never runs while a compile or test runs, because one shared core skews every number.

- `bench-lock` wraps commands in `flock /var/lock/idb-bench`. Benchmarks take it exclusive (`-x`); builds, tests, and CI jobs take it shared (`-s`).
- A benchmark waits for running builds to finish, and new builds wait for the benchmark.
- Before a run, set the CPU governor to `performance`; record CPU model, kernel, governor, and run count with every result, per `BENCHMARKS.md` rules.
- `BENCHMARKS.md` does not exist yet. Create it before the first published number.

**Backups.** The server is the only live copy of the tracker.

- `forgejo-dump.timer` and its service already exist under `scripts/factory/backup/`. Enable them on the box.
- Copy the dump off the box to the laptop with `rsync`. The laptop keeps the latest copy.
- Code lives in the box repository, with the GitHub copy from Erich's pushes. Push at each milestone so GitHub stays close behind.
- Restore is proven only when the tracker restore test (task 50) passes.

**Security.**

- Agents run as `idbagent`, never root. No sudo.
- The only stored credentials are the tracker token and the two agent logins, in `~/.config/`, mode 600, never in the repo.
- No GitHub key and no personal data on the server.
- Forgejo and other web UIs bind to `127.0.0.1` only and are reached through the SSH tunnel.
- The gate script, `teeth/`, and `CLAUDE.md` are owned by `idbowner` and read-only to agents.

## Disk and worktree hygiene

Fixed-price disks still fill up.

- A cleanup job removes worktrees with no commit in a set number of days and runs `cargo clean` on their `target/` directories.
- A disk-space check runs nightly. It opens a tracker issue when free space falls below a set share, so the box never stops mid-run.
- The cleanup job and the check run with no model.

## Open decisions

1. **Provider confirmation.** FiberState Ryzen 5700G class at about $70 per month. Confirm cores, RAM, NVMe, US location, and price on the order page. The ceiling is $100.
2. **Move to 16 cores.** Decide only if measured waiting for build slots shows cores are the limit.
3. **Worktree paths.** Fixed set of worktree paths or one shared build directory. Decide after the cache measurement.
