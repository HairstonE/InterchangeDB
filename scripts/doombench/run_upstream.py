"""Run CedarDB's upstream DOOMbench driver against IDB, without editing upstream.

usage: run_upstream.py [--upstream DIR] [--duration S] [--viewers N]
                       [--replay-duration S] [--replay-only]

Upstream (`~/.cache/idb-doombench/upstream` unless `--upstream` or
`DOOMBENCH_UPSTREAM` says otherwise) picks an adapter with
`importlib.import_module("adapters.<name>")`, so it needs no registry. This
launcher puts upstream on `sys.path`, imports the `adapters` namespace package
and appends `scripts/doombench/adapters` to its `__path__`; then
`adapters.interchangedb` resolves to this repository's file. Results go to
`./results/`, as upstream writes them. Needs `IDB_PGSERVER`.

Without a setting flag it runs upstream `benchmark.py` as `__main__` through
`runpy`, byte for byte unmodified, with the argument `interchangedb`: the
60-second parts of upstream. The driver has no flags for sizes (the constants
`DURATION`, `VIEWERS`, `REPLAY_DURATION` are module globals), so for a smoke
run the flags import `benchmark` as a module, set those constants, and repeat
the 10 lines of upstream's `__main__` block (`run_one`, `save_result`, then
`render.main()`). `--replay-only` does the same with `run_replay_only`.
"""
import argparse
import os
import runpy
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
DEFAULT_UPSTREAM = Path.home() / ".cache" / "idb-doombench" / "upstream"


def register_adapters(upstream):
    """Make `adapters.interchangedb` importable from this repository."""
    sys.path.insert(0, str(upstream))
    import adapters

    adapters.__path__.append(str(HERE / "adapters"))
    return adapters


def parse_arguments(argv):
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--upstream", default=os.environ.get("DOOMBENCH_UPSTREAM", DEFAULT_UPSTREAM))
    parser.add_argument("--duration", type=int, help="seconds per part (upstream: 60)")
    parser.add_argument("--viewers", type=int, help="render viewers, 1..4 (upstream: 4)")
    parser.add_argument("--replay-duration", type=int, help="seconds of replay (upstream: 10)")
    parser.add_argument("--replay-only", action="store_true")
    return parser.parse_args(argv)


def main(argv):
    args = parse_arguments(argv)
    upstream = Path(args.upstream).resolve()
    if not os.environ.get("IDB_PGSERVER"):
        sys.exit("IDB_PGSERVER is not set: give the path of the idb-pgserver binary")
    register_adapters(upstream)
    sizes = (args.duration, args.viewers, args.replay_duration)
    if all(size is None for size in sizes) and not args.replay_only:
        sys.argv = [str(upstream / "benchmark.py"), "interchangedb"]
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
        if args.replay_only:
            benchmark.run_replay_only("interchangedb")
        else:
            result = benchmark.run_one("interchangedb")
            benchmark.save_result("interchangedb", result)
    except Exception as error:
        import traceback

        print(f"ERROR running interchangedb: {error}", file=sys.stderr)
        traceback.print_exc()
        sys.exit(1)
    import render

    render.main()


if __name__ == "__main__":
    main(sys.argv[1:])
