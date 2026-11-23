# Twitter Likes Manager

Keeps a local, searchable copy of everything you liked on X: text, quoted tweets, photos, videos, avatars and link cards, so it stays available after the original is deleted.

Built with Rust and [gpui-kit](https://gpui-kit.com/). macOS, Google Chrome required for syncing.

```bash
cargo run --release
```

- **Sync new likes** opens Chrome with the app's own profile (sign in to X there once), scrolls your Likes and stops when it reaches likes already archived. **Full resync** reads the whole timeline.
- Media downloads run after each sync; **Download missing files** retries anything left.
- Search covers tweet text, quoted tweets and authors. Tags, deletion (remembered across syncs), export to `archive.db` + `likes.json`, and import of `like.js` from X's data archive are in the app.

Data lives in `~/Library/Application Support/Twitter Likes Manager`.
