# Security policy

## Supported versions

Only the latest 0.x release gets security fixes.

## Report a vulnerability

Do not open a public issue. Use GitHub's private reporting instead:
go to the [Security tab](https://github.com/b-luu/apisip/security) and choose
"Report a vulnerability".

Include the apisip version, what you did, and what you saw. Do not include
real credentials.

You can expect an answer within 7 days. If the report is valid, we agree on a
fix and a disclosure date with you, and we credit you in the release notes
unless you prefer not to be named.

## Scope

apisip sends the credentials in `.env` to the API in `apisip.toml`. Reports
about leaking those credentials (in logs, error messages, redirects or
next-page links to other hosts) are in scope.

## Trust model

apisip runs with your credentials and writes what it receives. Point it only
at specs and APIs you trust. This section says what each input can make
apisip do, what apisip guards against, and what it does not.

### The spec

The spec decides where requests go (`servers`), which auth schemes apply, and
where OAuth2 fetches its token (`tokenUrl`). `init` and `update` copy these
into `apisip.toml`. After each of them, read `base_url`, any `token_url` and
every stream's `params` before the next `run`. Use the spec published by the
API's vendor, not a copy from an unknown source.

- `apisip.toml` fills `${VAR}` references from the environment. Since 0.1.2,
  `init` and `update` never take a `${` from the spec, and spec text quoted in
  comments cannot add TOML of its own. Earlier versions could be made to send
  any environment variable to the spec's server
  ([GHSA-q7qj-qp22-mmrc](https://github.com/b-luu/apisip/security/advisories/GHSA-q7qj-qp22-mmrc)).
- The names of the credential variables come from the spec title (and
  scheme names): a spec titled "OpenAI" gives `OPENAI_API_KEY`. When that
  variable is set in your shell, `init` offers its value and writes it to
  `.env`, and at run time the shell takes precedence over `.env`. Check that
  `base_url` is the API you meant before the first run.
- An `apisip.toml` you did not write yourself is as untrusted as an unknown
  spec: it names the hosts and the environment variables apisip sends, and
  the S3 endpoint that receives your exported data and signed S3 requests
  (`http://` allowed).
- A spec given as a URL is fetched with redirects followed. The download
  is limited to 64 MiB of decoded data and five minutes.

While reading the spec, apisip follows only local `$ref`s (inside the same
document) and fetches no other URL. Only a stream's response schema is
copied with its refs inlined; parameters, headers and security schemes are
read from the spec in place. Recursive refs are cut. One inlined schema
follows no more refs once it holds 20,000 nodes and copies nothing more once
it holds 100,000, where a long string or key counts one node per 64 bytes. The
cut parts become untyped, and `init` and `check` warn about the stream. `init`
and `check` hold one inlined schema at a time. What still grows with the
number of list endpoints is linear: each stream's schema holds at most
100,000 nodes, up to about 25 MB written twice (`schemas/` and its baseline
in `.apisip/`), and `update`, which plans every stream before writing any,
holds every stream's schema in memory at once.

### Credentials

- Credentials go only to the API's own host, over the same scheme and port or
  upgraded to https. A redirect or a next-page link to another host fails the
  stream instead of receiving them. The exception is the OAuth2 client id and
  secret, which go to the `token_url`, possibly on another host.
- Values filled from `${VAR}` references in `apisip.toml` are masked in
  API request URLs, logs and HTTP error messages. A value shorter than 6
  characters is masked only where it is a whole query value.
- `http://` is accepted for `base_url`, `token_url` and the spec URL without
  a warning. Use `https://` whenever the API offers it.
- `init` lists `.env` in `.gitignore`. Keep it out of version control, and
  give apisip a key with read access only when the API offers one.

### API responses

- Records are written as received (JSONL) or typed from the schema
  (Parquet). apisip does not execute anything from a response.
- A page that repeats the previous one stops pagination.
- An API response body over `max_response_mb` (default 64 MB) fails the
  stream, and an OAuth2 token response over 1 MB fails the streams that need the token, so a huge
  or endless response cannot exhaust memory. A stream with more
  than `max_pages` pages in one run (default 1000, 0 for no limit) fails, so
  an API that paginates forever cannot keep a run going.
- A next-page link or a redirect fails the stream unless it stays on the
  API's host, over the same scheme and port or upgraded from http to https.
- `base_url` and `token_url` may point at a loopback, private or link-local
  address: they are written by `init` and reviewed by you, so apisip trusts
  them. What it checks is that this stays true. `init` records the address
  class of each host name (public, private, loopback or link-local) under
  `address_class` in `apisip.toml`, and `update` does the same for a host
  that a new spec or auth brings in. `run` and `check` resolve each name
  once, refuse to connect when an address has another class, and connect
  only to the addresses they checked, so a DNS answer that changes later,
  for example to `169.254.169.254`, is not requested. Not checked: IP
  literals, whose class cannot change; host names written with `${VAR}`,
  so that the value never lands in `apisip.toml`; hosts with no recorded
  class, for which `run` and `check` print a warning; and requests sent
  through an HTTP proxy, which resolves the name itself.
- The spec URL host gets the same check when the spec is downloaded again:
  `init` records its class with the others, and `update` (or a command that
  finds no spec snapshot in `.apisip/`) refuses to download the spec when
  the host now resolves to another class. `init` itself trusts the URL you
  give it, as `update --spec` does for a new host, which it then records.
  A redirect from the spec URL may go to another host without a class
  check. For downloads through an HTTP proxy, the proxy resolves the host
  name itself and apisip cannot pin the connection to the checked addresses.
- The parts of API response bodies shown in error messages, and the spec
  text that `init` prints, have their control characters replaced by spaces,
  so they cannot send terminal escape sequences.
- Known gap: some text is still printed without removing control
  characters: field names, from the spec or from records, in the schema and
  drift reports of `run`, `check`, `inspect` and `update`; auth scheme names
  from the spec in `update`; and text cursor values from records, shown as the
  watermark and last range by `inspect` and in the overlap note of `run`.

### The destination

- The output contains whatever the API returned, which can include personal
  data. Protect the destination as you protect the source system.
- The DuckDB views in `_apisip/views/` are SQL files that you run with
  `.read`. Anyone who can write to the destination can change them, so limit
  write access to the destination to apisip and its operators.
- On S3, give apisip credentials limited to its own prefix: it lists,
  reads, writes and deletes there, so `s3:ListBucket` needs a prefix
  condition.

### Installing

- `cargo install apisip` builds the crate published on crates.io. Since
  0.1.1, releases are published from this repository's CI through crates.io
  trusted publishing, not with a personal token.
- The shell installer and the release archives are downloaded over HTTPS
  from GitHub releases. Each archive has a `.sha256` file:

  ```sh
  sha256sum -c apisip-x86_64-unknown-linux-musl.tar.xz.sha256
  ```

  The checksum detects a corrupted download, not a tampered release, because
  it comes from the same place.
- Releases after 0.5.0 are signed with
  [GitHub artifact attestations](https://docs.github.com/en/actions/concepts/security/artifact-attestations),
  which prove that this repository's release workflow produced the file.
  Check a download with the [GitHub CLI](https://cli.github.com), with the
  version you downloaded in place of `<version>`:

  ```sh
  gh attestation verify apisip-x86_64-unknown-linux-musl.tar.xz \
    --repo b-luu/apisip --signer-workflow b-luu/apisip/.github/workflows/release.yml \
    --source-ref "refs/tags/v<version>"
  ```

  Each release also carries the attestation bundle as `apisip.intoto.jsonl`,
  for the `--bundle` option. The shell installer does not check it.
