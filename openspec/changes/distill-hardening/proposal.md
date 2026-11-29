## Why

A read-only bug pass over the distiller found three real gaps: `claude -p` ran with its default tools from `~`, so a
transcript line could make the model Read a file into the summary; the direct (protected) route stripped only two
endpoint variables; and one group raising an unexpected exception aborted the whole run, logging its project path.

## What changes

- `claude -p` runs with `--tools ""`.
- The direct route strips every endpoint, login-override and proxy variable in `PROXY_ENV`.
- Each group runs in `run_group`, which never raises; the log carries the date and exception type, and the error text
  only for errors the pipeline raises on purpose. No project path.

## Impact

`scripts/cchv-distill.py`, `scripts/test_cchv_distill.py`. The installed copy `~/.local/bin/cchv-distill` is refreshed at deploy.
