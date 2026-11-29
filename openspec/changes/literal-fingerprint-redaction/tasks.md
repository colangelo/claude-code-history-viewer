## 1. Engine and CLI
- [x] 1.1 `Rule::Literal`, `set_literals` (16-byte minimum, once per process), `literal_spans`
- [x] 1.2 `--literal-fingerprint` reads stdin and adds `--rule literal`
## 2. Tests and docs
- [x] 2.1 unit tests: value validation, find-by-value and replace-vs-flag, name match for the messaging token
- [x] 2.2 `docs/archive/deployment.md` recipe, CHANGELOG 0.44.3
## 3. Release
- [ ] 3.1 gate, tag cchv-v0.44.3, hand-off to infra with the dry-run and redact commands
