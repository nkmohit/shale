## Summary

<!-- Describe what this pull request changes and why. Link any related issues (e.g. Closes #123). -->

## Verification Checklist

- [ ] `cargo fmt --all -- --check` passes with zero formatting diffs
- [ ] `cargo clippy --workspace --all-targets --locked -- -D warnings` passes with zero warnings
- [ ] `cargo test --workspace` passes (new unit/integration tests added for new behavior or bug fixes)
- [ ] Crate boundaries preserved (`shale-core` has zero UI/HTTP/SQLite/fs deps; `shale-ui` performs zero network/SQLite/disk I/O)
- [ ] No blocking I/O, SQLite queries, or synchronous OS keychain calls on the GPUI UI thread
- [ ] No secret leaks (API keys and MCP credentials stay in `SecretStore` / `SecretKey`, redacted in logs, excluded from SQLite, URLs, and exports)
- [ ] Performance and size budgets verified (`target/release/shale` < 30 MB; `shale-bench ci --fail-on-budget` passes when applicable)

## Screenshots / Benchmarks (if applicable)

<!-- Attach before/after screenshots for UI changes or benchmark output for performance-sensitive changes. -->
