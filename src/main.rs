mod backup;
mod capture;
mod download;
mod jobs;
mod parse;
mod profiles;
mod store;
mod ui;

use std::path::PathBuf;

use anyhow::Result;

/// Root data folder: `~/Library/Application Support/Twitter Likes Manager`,
/// or `$TLM_DATA_DIR`. Holds the Main profile and `profiles/`.
pub fn root_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("TLM_DATA_DIR") {
        return PathBuf::from(dir);
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    home.join("Library/Application Support/Twitter Likes Manager")
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("cli") {
        return cli(&args[1..]);
    }
    ui::run(root_dir());
    Ok(())
}

/// Headless commands, handy for scripting and for testing on a data copy.
/// Acts on the active profile.
fn cli(args: &[String]) -> Result<()> {
    let profile = profiles::Profiles::load(&root_dir()).active();
    eprintln!("profile: {}", profile.name);
    let data_dir = profile.dir;
    let store = store::Store::open(&data_dir)?;
    match args.first().map(String::as_str) {
        Some("rebuild") => {
            let (captures, tweets) =
                store.rebuild_from_captures(&|message| eprintln!("{message}"))?;
            println!("rebuilt from {captures} captures, {tweets} tweets");
        }
        Some("search") => {
            let started = std::time::Instant::now();
            let query = store::TweetQuery {
                search: args.get(1).cloned().unwrap_or_default(),
                ..Default::default()
            };
            let ids = store.query_ids(&query)?;
            println!("{} results in {:?}", ids.len(), started.elapsed());
            for id in ids.iter().take(5) {
                if let Some(tweet) = store.load_tweet(id)? {
                    println!(
                        "@{} {}: {}",
                        tweet.author.username,
                        tweet.id,
                        tweet.text.chars().take(80).collect::<String>()
                    );
                }
            }
        }
        Some("export") => {
            let parent = args
                .get(1)
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            println!("exported to {}", store.export_to(&parent)?.display());
        }
        Some("backup") => {
            let jobs = jobs::Jobs::new(data_dir.clone());
            jobs.start(jobs::Job::BackupAccount { auth_token: None });
            while jobs.is_running() {
                std::thread::sleep(std::time::Duration::from_secs(2));
            }
            println!("{:?}", jobs.take_finished());
        }
        Some("download") => {
            let jobs = jobs::Jobs::new(data_dir.clone());
            jobs.start(jobs::Job::DownloadMissing);
            while jobs.is_running() {
                std::thread::sleep(std::time::Duration::from_secs(2));
                eprintln!("{}", jobs.status().message);
            }
            println!("{:?}", jobs.take_finished());
        }
        _ => {
            println!("account: {:?}", store.account()?);
            println!("needs rebuild: {}", store.needs_rebuild()?);
            println!("{:#?}", store.stats()?);
            println!(
                "tags: {:?}",
                store
                    .tags()?
                    .iter()
                    .map(|tag| (&tag.name, tag.count))
                    .collect::<Vec<_>>()
            );
        }
    }
    Ok(())
}
