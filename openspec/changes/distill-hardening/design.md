## Required tests

| Requirement | Test | Verifies |
|---|---|---|
| The summariser has no tools | `test_claude_call_has_no_tools` | `--tools ""` on both routes |
| Direct route strips overrides | `test_direct_route_strips_every_endpoint_and_login_override` | no `PROXY_ENV` name reaches the child; aiproxy route keeps its key |
| A bad group does not abort the run | `test_one_malformed_group_does_not_abort_the_run` | later groups run; log has no path |
