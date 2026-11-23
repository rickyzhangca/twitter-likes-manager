//! Profiles: one archive (database, media, captures, Chrome login) per X
//! account. The original archive in the root folder is the "Main" profile;
//! others live in `profiles/<folder>/`. `profiles.json` lists them.

use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    pub name: String,
    /// Empty for the Main profile (the root folder).
    pub folder: String,
    pub dir: PathBuf,
}

#[derive(Default, Serialize, Deserialize)]
struct Registry {
    #[serde(default)]
    active: String,
    #[serde(default)]
    profiles: Vec<Entry>,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    name: String,
    folder: String,
}

pub struct Profiles {
    root: PathBuf,
    registry: Registry,
}

impl Profiles {
    pub fn load(root: &Path) -> Self {
        let registry = std::fs::read(root.join("profiles.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self {
            root: root.to_owned(),
            registry,
        }
    }

    pub fn all(&self) -> Vec<Profile> {
        let main = Profile {
            name: "Main".into(),
            folder: String::new(),
            dir: self.root.clone(),
        };
        std::iter::once(main)
            .chain(self.registry.profiles.iter().map(|entry| Profile {
                name: entry.name.clone(),
                folder: entry.folder.clone(),
                dir: self.root.join("profiles").join(&entry.folder),
            }))
            .collect()
    }

    pub fn active(&self) -> Profile {
        let all = self.all();
        all.iter()
            .find(|profile| profile.folder == self.registry.active)
            .cloned()
            .unwrap_or_else(|| all[0].clone())
    }

    pub fn set_active(&mut self, folder: &str) -> Result<()> {
        self.registry.active = folder.to_owned();
        self.save()
    }

    pub fn create(&mut self, name: &str) -> Result<Profile> {
        let name = name.trim();
        if name.is_empty() {
            bail!("Profile name can't be empty.");
        }
        if self
            .all()
            .iter()
            .any(|profile| profile.name.eq_ignore_ascii_case(name))
        {
            bail!("A profile named \"{name}\" already exists.");
        }

        let base: String = name
            .chars()
            .map(|c| {
                if c.is_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect::<String>()
            .trim_matches('-')
            .to_owned();
        let base = if base.is_empty() {
            "profile".to_owned()
        } else {
            base
        };
        let mut folder = base.clone();
        let mut n = 2;
        while self.root.join("profiles").join(&folder).exists() {
            folder = format!("{base}-{n}");
            n += 1;
        }

        std::fs::create_dir_all(self.root.join("profiles").join(&folder))?;
        self.registry.profiles.push(Entry {
            name: name.to_owned(),
            folder: folder.clone(),
        });
        self.registry.active = folder.clone();
        self.save()?;
        Ok(self.active())
    }

    fn save(&self) -> Result<()> {
        std::fs::create_dir_all(&self.root)?;
        let path = self.root.join("profiles.json");
        let tmp = self.root.join("profiles.json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&self.registry)?)?;
        std::fs::rename(tmp, path)?;
        Ok(())
    }
}
