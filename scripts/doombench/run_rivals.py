"""Run CedarDB's upstream DOOMbench driver against the rivals: Postgres and DuckDB.

usage: run_rivals.py ADAPTER [--upstream DIR] [--out DIR] [--duration S]
                     [--viewers N] [--replay-duration S] [--dry-run]

ADAPTER is an upstream adapter name:
  postgres          Postgres 18 in Docker (upstream default image and settings).
  pg_duckdb         Postgres with the pg_duckdb extension in Docker. Queries run in DuckDB.
  pg_to_duckdb_etl  Postgres in Docker for the writes, plus an in-memory DuckDB that is
                    copied from Postgres every second (upstream default) for the renders.

Each adapter uses the upstream Docker setup with its DEFAULT configuration, unmodified.
One exception: `pg_duckdb` uses the image `pgduckdb/pgduckdb:17-v1.1.1`, not the upstream
default `17-main`. NOTE: on `17-main` the run failed in `sprites/player.sql` with "Current
transaction is aborted"; with `17-v1.1.1` the run finished (scratch notes, 2026-12-17).
Set `PG_DUCKDB_IMAGE` to override the pin.

Like `run_upstream.py`, it uses the upstream checkout (`~/.cache/idb-doombench/upstream`
unless `--upstream` or `DOOMBENCH_UPSTREAM` says otherwise) and runs `benchmark.py`
unmodified. Without a size flag it runs upstream `benchmark.py` as `__main__` with the
adapter name: the 60-second parts of upstream. With a size flag it imports `benchmark`, sets
`DURATION`, `VIEWERS` and `REPLAY_DURATION`, and repeats the `run_one` and `save_result`
steps of upstream's `__main__` block. Upstream writes results to `./results/`, so the
launcher changes into `--out` (default `./results-rivals`) first; the JSON is then at
`<out>/results/<adapter>.json`.

It never touches the system Postgres at `/run/postgresql`: the databases run in Docker
containers on the upstream ports (25432, 45432, 55432). It prints no password. Upstream
uses a fixed throwaway password inside its own containers.

`--dry-run` prints the commands and the environment and starts nothing. Docker needs the
`docker` group; where `sg` is missing, start the launcher with
`newgrp docker < script.sh`.
"""
import argparse
import os
import runpy
import sys
from pathlib import Path

DEFAULT_UPSTREAM = Path.home() / ".cache" / "idb-doombench" / "upstream"
DEFAULT_OUT = Path("results-rivals")

# Per adapter: the default image and host port in the upstream adapter, and the
# environment variable that sets each. `pinned_image` is the one detuning-free exception.
ADAPTERS = {
    "postgres": {"image_var": "POSTGRES_IMAGE", "image": "postgres:18", "port": 25432},
    "pg_duckdb": {
        "image_var": "PG_DUCKDB_IMAGE",
        "image": "pgduckdb/pgduckdb:17-main",
        "pinned_image": "pgduckdb/pgduckdb:17-v1.1.1",
        "port": 45432,
    },
    "pg_to_duckdb_etl": {"image_var": "PG_ETL_IMAGE", "image": "postgres:18", "port": 55432},
}


def environment_for(adapter, environ):
    """The environment variables this launcher sets for the adapter (not secrets)."""
    settings = ADAPTERS[adapter]
    pinned = settings.get("pinned_image")
    if pinned and settings["image_var"] not in environ:
        return {settings["image_var"]: pinned}
    return {}


def image_for(adapter, environ):
    settings = ADAPTERS[adapter]
    return environ.get(settings["image_var"]) or environment_for(adapter, environ).get(
        settings["image_var"], settings["image"]
    )


def parse_arguments(argv):
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("adapter", choices=sorted(ADAPTERS))
    parser.add_argument("--upstream", default=os.environ.get("DOOMBENCH_UPSTREAM", DEFAULT_UPSTREAM))
    parser.add_argument("--out", default=DEFAULT_OUT, help="directory for results/<adapter>.json")
    parser.add_argument("--duration", type=int, help="seconds per part (upstream: 60)")
    parser.add_argument("--viewers", type=int, help="render viewers, 1..4 (upstream: 4)")
    parser.add_argument("--replay-duration", type=int, help="seconds of replay (upstream: 10)")
    parser.add_argument(
        "--dry-run", action="store_true", help="print the commands and environment, start nothing"
    )
    parser.epilog = "pg_duckdb uses image pgduckdb/pgduckdb:17-v1.1.1 (upstream default 17-main fails)."
    return parser.parse_args(argv)


def describe(args, upstream, out):
    """The lines of a dry run: what a real run would do."""
    adapter = args.adapter
    settings = ADAPTERS[adapter]
    sizes = (args.duration, args.viewers, args.replay_duration)
    if all(size is None for size in sizes):
        driver = f"{sys.executable} {upstream / 'benchmark.py'} {adapter}"
    else:
        driver = (
            f"{sys.executable} import benchmark; DURATION={args.duration or 'upstream'} "
            f"VIEWERS={args.viewers or 'upstream'} REPLAY_DURATION={args.replay_duration or 'upstream'}; "
            f"run_one({adapter!r}); save_result({adapter!r})"
        )
    lines = [
        f"adapter: {adapter}",
        f"working directory: {out}",
        f"driver: {driver}",
        f"docker image: {image_for(adapter, os.environ)}",
        f"docker command: docker run -d --rm -e POSTGRES_PASSWORD=<upstream default, not shown> "
        f"-p {settings['port']}:5432 {image_for(adapter, os.environ)}",
        f"results: {out / 'results' / (adapter + '.json')}",
    ]
    for name, value in environment_for(adapter, os.environ).items():
        lines.append(f"environment set: {name}={value}")
    if not environment_for(adapter, os.environ):
        lines.append("environment set: (none)")
    return lines


def main(argv):
    args = parse_arguments(argv)
    upstream = Path(args.upstream).resolve()
    out = Path(args.out).resolve()
    if args.dry_run:
        print("\n".join(describe(args, upstream, out)))
        return
    if not (upstream / "benchmark.py").exists():
        sys.exit(f"upstream checkout not found at {upstream}")
    os.environ.update(environment_for(args.adapter, os.environ))
    out.mkdir(parents=True, exist_ok=True)
    os.chdir(out)
    sys.path.insert(0, str(upstream))
    sizes = (args.duration, args.viewers, args.replay_duration)
    if all(size is None for size in sizes):
        sys.argv = [str(upstream / "benchmark.py"), args.adapter]
        runpy.run_path(str(upstream / "benchmark.py"), run_name="__main__")
        return
    import benchmark

    if args.duration is not None:
        benchmark.DURATION = args.duration
    if args.viewers is not None:
        assert 1 <= args.viewers <= 4, "the seeds hold four players"
        benchmark.VIEWERS = tuple(range(1, args.viewers + 1))
    if args.replay_duration is not None:
        benchmark.REPLAY_DURATION = args.replay_duration
    try:
        result = benchmark.run_one(args.adapter)
        benchmark.save_result(args.adapter, result)
    except Exception as error:
        import traceback

        print(f"ERROR running {args.adapter}: {error}", file=sys.stderr)
        traceback.print_exc()
        sys.exit(1)
    import render

    render.main()


if __name__ == "__main__":
    main(sys.argv[1:])
