# Vendored Native Shell (NSH)

Source: Native Shell 0.10.0, commit `4d053723fb0cb44f6f424b5d5bd25aa31f0adfe5`, Apache-2.0 (`LICENSE-APACHE`).

These are the crates the Kiki Dive desktop app needs on macOS and Windows, plus
the optional path dependencies Cargo must be able to resolve. The sources are
unmodified; only the packaging differs from upstream:

- `Cargo.toml`: `members` lists `crates/*`; `exclude` and `default-members` are gone.
- Most `crates/*/tests` directories and all `[[test]]`, `[[bench]]` and
  `[[example]]` entries are not vendored.

Do not patch these sources for product needs. Extend from `apps/kiki-dive`, and
update by replacing the whole snapshot.
