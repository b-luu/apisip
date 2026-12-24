# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.5.0](https://github.com/b-luu/apisip/compare/v0.4.3...v0.5.0) - 2026-12-24

### Added

- *(config)* move from chrono and humantime to jiff
- *(inspect)* show the page count of each stream's runs
- warn when the environment overrides a variable in .env

### Fixed

- *(deps)* raise serde_json floor to 1.0.157
- *(update)* sanitize schema field names in output
- *(cmd)* keep environment shadow warnings private
- *(deps)* replace yanked pin-project-lite release
- *(spec)* mask credentials in download errors
- *(update)* explain when an unset URL scheme hides a host
- *(spec)* verify host checks and download caps work together
- *(env)* read the first variable after a UTF-8 BOM
- *(config)* read timestamps and durations exactly as before the jiff move
- *(run)* describe the epoch setting, not the value, in the cap warning
- *(run)* name the epoch unit in the far-future cursor warning
- *(incremental)* cap far-future epoch-number cursors
- *(incremental)* track the boundary records for each cursor kind
- *(incremental)* order cursor values of different kinds by kind
- *(http)* strip control characters from the address_class warning
- *(http)* compare address_class IP keys as addresses
- *(http)* never show an IP from ${VAR} in the address_class warning
- *(http)* warn about address_class entries that are never checked
- *(update)* keep a relative token_url relative when its query holds a URL
- *(update)* point the unreadable-host warning at a remedy that records it
- *(update)* name an unset-scheme token_url and correct the warning
- *(update)* record each readable host and name the unreadable URL
- *(spec)* cap the size and time of a spec download
- *(update)* warn about an unrecorded spec host update will not record
- *(update)* check the address class of the spec URL host
- *(inspect)* say "1 page" instead of "1 pages"
- never fail init or check on a .env the warning cannot read
- *(update)* strip control characters from printed refusal reasons
- *(update)* name the refusal reason instead of reporting a removal
- *(http)* say the stream has more than max_pages pages, not that it has a next page
- *(http)* let max_pages pass a stream that ends with an empty page

### Other

- *(release)* merge main into the v0.5.0 integration
- *(update)* verify schema drift and retained field notices
- *(update)* cover a relative token_url without a variable
- *(spec)* report an oversized success without dumping the body
- *(state)* [**breaking**] keep state types internal
- *(config)* fold the duration match so every arm is tested
- pin offset bounds, negative offsets and the one-day staging edge
- *(config)* pin exact and sub-nanosecond fractions in the old syntax
- pin every time and duration format before the crate swap
- say the cursor cap covers epoch numbers too
- *(incremental)* say beyond also caps epoch numbers
- *(e2e)* a plain incremental run warns of no boundary overflow
- [**breaking**] narrow the library API to what the binary and tests use
- *(http)* cover an IPv6 host from ${VAR} in the address_class warning
- *(update)* cover a `?` or `#` before an embedded URL in token_url
- *(update)* a relative token_url is not reported unreadable
- *(readme)* name the spec download limits
- *(inspect)* stop the per-run prefix shadowing pages()
- mention the warning when the environment overrides .env
- cover an empty .env placeholder in the override warning
- *(release)* compare the dist version as a plain string
- *(release)* check that install-dist pins cargo-dist-version
- *(release)* keep the dist version out of the release edits patch
- *(deps)* bump the cargo-minor-patch group across 1 directory with 9 updates

### Changed

- *(incremental)* cursor values of different kinds compare by kind: a timestamp
  is below a number, and a number is below text. They used to compare as text,
  which is not transitive (`9 < 10 < "1a" < 9`), so for a cursor field that
  mixes kinds, the records kept at the highest cursor could depend on the order
  the records arrived in. The records at the watermark are now tracked for each
  kind, so a stray value of another kind (`""`, `0`, `"N/A"`) in a timestamp
  cursor no longer makes the next run write them again. When a `--full-refresh`
  run sees mostly values of another kind than the stored watermark, the kind
  order now decides which watermark is kept.

## [0.4.3](https://github.com/b-luu/apisip/compare/v0.4.2...v0.4.3) - 2026-12-21

### Other

- update Cargo.lock dependencies

## [0.4.2](https://github.com/b-luu/apisip/compare/v0.4.1...v0.4.2) - 2026-12-02

### Other

- update Cargo.lock dependencies

## [0.4.1](https://github.com/b-luu/apisip/compare/v0.4.0...v0.4.1) - 2026-11-18

### Fixed

- *(http)* require a scheme to start with a letter
- *(http)* read a URL's host only after a real scheme
- *(release)* build aarch64-apple-darwin on macos-15

### Other

- *(http)* reuse one env var in the authority test
- Merge remote-tracking branch 'origin/main' into ci/nix-build-only
- *(contributing)* run the local dist check in a clean checkout
- *(nix)* fail the dist check on new untracked files
- *(contributing)* make the release.yml check's sed portable to BSD
- *(nix)* check release.yml against dist output
- *(deps)* bump the cargo-minor-patch group with 3 updates ([#140](https://github.com/b-luu/apisip/pull/140))
- *(http)* write the gzip test payload without an extra copy
- *(nix)* skip the Nix job on pushes that only touch code
- *(http)* pin that max_response_mb counts decoded gzip bytes
- *(nix)* build the flake without running the tests

## [0.4.0](https://github.com/b-luu/apisip/compare/v0.3.0...v0.4.0) - 2026-11-10

### Fixed

- *(views)* bound the history by the commit time after an empty snapshot
- compare integer cursors exactly above 2^53
- *(update)* do not record address classes for old hosts the old config hides

### Other

- pin integer and float comparison at the i128 limits
- *(release)* compare the dist checksum the same way on every runner
- *(release)* install dist from a checksum-pinned archive
- *(http)* check that the OAuth2 token client connects to the checked addresses

## [0.3.0](https://github.com/b-luu/apisip/compare/v0.2.0...v0.3.0) - 2026-11-05

### Fixed

- *(http)* keep the address module inside the crate
- *(http)* name one address_class entry in the refusal hint
- *(http)* keep http_client inside the crate
- *(http)* match address_class keys in any case
- *(update)* record the address class of a new host ([#97](https://github.com/b-luu/apisip/pull/97))
- *(http)* still record the base_url host when token_url has an unset variable
- *(update)* record the address class of a new host
- let capped timestamps still choose the cursor kind
- keep far-future cursors from moving the watermark
- *(detect)* key the description fallback and extension walk by content
- *(http)* skip a token_url host filled from ${VAR} and classify NAT64
- *(http)* refuse a configured host whose address class changed

### Other

- Merge remote-tracking branch 'origin/main' into fix/address-class
- *(http)* check that ApiClient::build connects to the checked addresses ([#99](https://github.com/b-luu/apisip/pull/99))
- Fix formatting and enhance contributing guidelines
- Update CONTRIBUTING.md for release process clarity
- *(http)* check that ApiClient::build connects to the checked addresses
- *(detect)* cover the extension walk's depth limit and key filter
- *(nix)* provide dist in the dev shell at the pinned version
- note when a recorded host is resolved
- describe the recorded address class
- *(auth)* share the token_url resolution

## [0.2.0](https://github.com/b-luu/apisip/compare/v0.1.4...v0.2.0) - 2026-11-04

### Fixed

- cap response size and page count for untrusted APIs ([#74](https://github.com/b-luu/apisip/pull/74))
- *(detect)* key the rate-limit parse cache by content
- *(detect)* parse each shared rate-limit description once
- *(http)* name max_response_mb only when the limit is hit
- *(auth)* cap the OAuth2 token response at 1 MB
- *(http)* cap response size and page count per stream
- *(spec)* borrow security schemes and test every inlining limit
- *(spec)* borrow parameters and cap every inlined copy
- *(spec)* bound inlining without losing streams or memory
- *(spec)* count long strings and keys against the inlining budget
- *(spec)* cap $ref inlining at 100,000 nodes

### Other

- *(security)* state the same-host rule for next links and redirects exactly
- *(spec)* pin the inlining ceiling boundary and Operation::param
- Merge remote-tracking branch 'origin/main' into fix/bound-ref-inlining
- fix the e2e doc comment placement and the boundary check
- cover the local commit lock and the boundary cap warning
- *(contributing)* sync dist pins when Dependabot bumps release.yml
- *(update)* keep environment references from the spec out of updates
- *(detect)* cover server-variable substitution in the base URL
- cover max_pages = 0 and a rejected max_response_mb = 0
- keep the unchecked-address gap explicit in SECURITY.md
- pin the limit defaults and the exact-limit boundaries
- *(security)* describe the inlining bounds that remain
- Merge branch 'main' into fix/bound-ref-inlining
- *(spec)* pin the inlining budget and depth limit boundaries
- Merge branch 'main' into fix/bound-ref-inlining
- *(security)* describe the inlining cap and what it leaves open

## [0.1.4](https://github.com/b-luu/apisip/compare/v0.1.3...v0.1.4) - 2026-10-30

### Fixed

- *(ci)* sync dist's checkout pin with the Dependabot bump
- *(spec)* parse YAML specs with serde-saphyr instead of serde_yaml_ng ([#64](https://github.com/b-luu/apisip/pull/64))
- *(spec)* parse YAML specs with serde-saphyr instead of serde_yaml_ng
- *(http)* strip control characters from response snippets in errors
- *(update)* count recent runs without drift when offering fields
- *(config)* allow only letters, digits, `_` and `-` in stream names

### Other

- *(deps)* bump tokio
- *(http)* cover the 300-character cut in response snippets
- *(update)* cover a run whose records were all quarantined
- *(security)* list auth scheme names and cursor values in the known gap
- *(security)* narrow the control-character known gap to field names

## [0.1.3](https://github.com/b-luu/apisip/compare/v0.1.2...v0.1.3) - 2026-10-29

### Fixed

- *(run)* re-check destination ownership at commit
- *(auth)* mask the token URL in the OAuth2 error message
- *(prompt)* keep the real default when the user accepts its cleaned display
- *(init)* strip control characters from spec text before printing it

### Other

- Potential fix for pull request finding 'CodeQL / Failure to use HTTPS URLs'
- Merge branch 'main' into fix/mask-token-url
- *(run)* read the folder id once per run for the owner check
- *(auth)* use https URLs in the authenticator tests
- *(security)* say what an S3 endpoint receives
- *(security)* apply review notes to the trust model
- *(security)* cover environment references and other spec-driven risks
- *(security)* describe the trust model and its known gaps

## [0.1.2](https://github.com/b-luu/apisip/compare/v0.1.1...v0.1.2) - 2026-10-28

### Fixed

- *(init)* strip control characters where spec text enters a comment
- *(detect)* keep spec titles and paths from breaking out of config comments
- *(detect)* never copy a ${VAR} reference from the spec into apisip.toml

## [0.1.1](https://github.com/b-luu/apisip/compare/v0.1.0...v0.1.1) - 2026-10-27

### Fixed

- *(deps)* bump zstd crates for RUSTSEC-2026-0391, 0398, 0403, 0410
- *(http)* count rate-limit reset waits toward retry.max_wait

### Other

- *(readme)* hide the Scorecard badge until the score recovers
- *(readme)* add CI, crates.io, MSRV and license badges ([#32](https://github.com/b-luu/apisip/pull/32))
- *(readme)* link the launch article ([#30](https://github.com/b-luu/apisip/pull/30))
- *(readme)* add CI, crates.io, MSRV and license badges
- *(readme)* link the launch article
- *(http)* bound the max_tries test so a retry loop fails fast
- *(contributing)* first release is done, trusted publishing is configured
- *(roadmap)* keep the bold on the topic only
- *(roadmap)* drop crates.io releases, shipped in 0.1.0

## [0.1.0](https://github.com/b-luu/apisip/releases/tag/v0.1.0) - 2026-10-23

First release. `apisip init` reads an OpenAPI or Swagger spec and writes
`apisip.toml` and `.env`. `apisip run` downloads every enabled stream to JSONL or
Parquet, on local disk or S3, with watermarks and a staged commit, so a failed
run leaves no data and moves no watermark. Parquet types come from the spec, and
generated DuckDB views give the current state and the history.
