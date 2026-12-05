# Project Guidelines

A private macOS app that archives the user's X (Twitter) likes locally — text, media, avatars, cards — so they survive deletion on X. Rust + [gpui-kit](https://gpui-kit.com/) (GPUI + gpui-component). Personal software: no backward-compatibility obligations except to the user's existing data folder.

## Build And Validate

- `cargo build`, `cargo clippy`, `cargo test`, `cargo fmt`. The toolchain is pinned in `rust-toolchain.toml` (gpui-pre needs a recent stable).
- `cargo run --release` starts the app.
- `cargo run -- cli` prints archive stats; `cli search <text>`, `cli rebuild`, `cli download` run headless.
- `TLM_DATA_DIR=/some/copy cargo run` points the app at another data folder. Test risky changes on a copy of the real data, never on `~/Library/Application Support/Twitter Likes Manager` itself. `TLM_PAGE=sync|settings` opens that page first, `TLM_SEARCH=<text>` starts with a search, `TLM_VIEW=grid` opens the grid, `TLM_LIGHTBOX=1` opens the first media in the lightbox, `TLM_WINDOW=2400x1400` sets the window size (useful for window screenshots).

## Architecture

- `src/profiles.rs` — one archive per X account. The root data folder is the "Main" profile; others live in `profiles/<folder>/` (same layout: archive.db, media/, sync-captures/, playwright-profile/). `profiles.json` stores the list and the active one. Each archive records its X handle (`meta.account`) on its first sync; later syncs signed in as another account are refused, and a first sync whose likes don't overlap an existing archive is rejected (capture deleted).
- `src/parse.rs` — X GraphQL `Likes` response parsing (tweets, quoted tweets, media, cards, polls, note tweets). Pure; unit-tested.
- `src/store.rs` — SQLite (rusqlite, bundled, FTS5 trigram). Schema, one-time migration from the old Electron database (`PRAGMA user_version` 2), queries, tags, deletions (tombstones in `deleted_tweets`), export, `like.js` import, rebuild from captures, pending-download bookkeeping.
- `src/capture.rs` — launches Google Chrome over CDP (chromiumoxide) with the archive's own profile (`playwright-profile/`, kept from the Electron era; needs `--use-mock-keychain` to read its cookies), scrolls the Likes timeline and appends every Likes response to `sync-captures/<time>/likes-responses.jsonl`.
- `src/backup.rs` — "Back up account": the signed-in account's own profile, posts/replies (`UserTweetsAndReplies`) and following list (`Following`), written to `account-backup/<time>/` as `following.csv`, `posts.md`, JSON, media and raw responses. Reuses `capture::Session` and `capture::sign_in` (which also applies a pasted `auth_token` cookie).
- `src/download.rs` — media/avatar/poster/card-image downloads: streams to `.part`, retries with backoff, records 404/410 in `unavailable_downloads`.
- `src/jobs.rs` — runs sync/download/rebuild/export/import on a worker thread (own tokio runtime and DB connection). The UI polls `JobStatus`; `archive_version` bumps tell it to reload.
- `src/ui/` — gpui-kit views: sidebar, virtual likes list (`list` + `ListState`), Sync and Settings pages. `image_cache.rs` bounds decoded images (archived photos are full-size originals).

## Conventions And Pitfalls

- Local file paths in the DB are relative to the data folder (`media/...`).
- Never delete or reset `media` rows on re-import: the local file may be the only copy left.
- Like order comes from the timeline `sortIndex` (`like_sort_index`, zero-padded to 20 digits), not from import time.
- Only icons listed in gpui-kit-assets' `default-icons.txt` are bundled; others render blank.
- Every lookup in hot SQL (stats, pending downloads) must be indexed; the DB has ~17k tweets and ~20k media rows.
