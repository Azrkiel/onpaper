# Rust vs Python benchmark harness

Offline comparison of `papers.py` and the Rust build on the same cases.

- `cases.py`: the paper, page, reference and status cases with expected answers.
- `importfc.py`: turns Firecrawl job exports into a replay directory (`index.json` + bodies).
- `run.py MODE REPLAY_DIR OUT.json BINARY`: runs every case (`rust`, `rust-render` or `python`) against the replay,
  recording wall time and peak memory of the process tree.
- `py_replay.py`: replays captured responses into `papers.py`.
- `score.py`: scores runs and prints accuracy, speed and memory.
- `mcp_probe.py BINARY --db DB serve`: checks the stdio MCP server.

Build the Rust binary for replay with `cargo build --release --features replay` and set
`ONPAPER_REPLAY=/path/to/replay`. The captured pages themselves are not included.
