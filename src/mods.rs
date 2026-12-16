//! `cc-central install-mods`: copy the Herdr app mods and themes of `herdr/`,
//! embedded in the binary, into `~/.config/herdr-app/{mods,themes}/`.
//!
//! An installed file that differs is either an older version or a local edit
//! (the README suggests editing the prompts in `pane-pr`), and the two can't
//! be told apart. So it is replaced, but a backup is kept next to it.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, ensure};

macro_rules! embed {
    ($($dest:literal <- $src:literal),* $(,)?) => {
        /// (path below the Herdr app's home, content)
        pub const FILES: &[(&str, &[u8])] = &[
            $(($dest, include_bytes!(concat!("../herdr/", $src)))),*
        ];
    };
}

// `gpui-kit.d.ts` is left out on purpose: the app writes it into each mod.
// `main.js` comes after the icons it uses, since Herdr reloads on every save.
embed! {
    "mods/attention-badge/jsconfig.json" <- "attention-badge/mods/attention-badge/jsconfig.json",
    "mods/attention-badge/mod.json" <- "attention-badge/mods/attention-badge/mod.json",
    "mods/attention-badge/main.js" <- "attention-badge/mods/attention-badge/main.js",
    "mods/pane-pr/jsconfig.json" <- "pane-pr/mods/pane-pr/jsconfig.json",
    "mods/pane-pr/mod.json" <- "pane-pr/mods/pane-pr/mod.json",
    "mods/pane-pr/cleanup.svg" <- "pane-pr/mods/pane-pr/cleanup.svg",
    "mods/pane-pr/close.svg" <- "pane-pr/mods/pane-pr/close.svg",
    "mods/pane-pr/merge.svg" <- "pane-pr/mods/pane-pr/merge.svg",
    "mods/pane-pr/pr.svg" <- "pane-pr/mods/pane-pr/pr.svg",
    "mods/pane-pr/split-down.svg" <- "pane-pr/mods/pane-pr/split-down.svg",
    "mods/pane-pr/split-right.svg" <- "pane-pr/mods/pane-pr/split-right.svg",
    "mods/pane-pr/unzoom.svg" <- "pane-pr/mods/pane-pr/unzoom.svg",
    "mods/pane-pr/zoom.svg" <- "pane-pr/mods/pane-pr/zoom.svg",
    "mods/pane-pr/main.js" <- "pane-pr/mods/pane-pr/main.js",
    "themes/catppuccin-frappe.json" <- "themes/catppuccin-frappe.json",
    "themes/catppuccin-latte.json" <- "themes/catppuccin-latte.json",
    "themes/catppuccin-macchiato.json" <- "themes/catppuccin-macchiato.json",
    "themes/catppuccin-mocha.json" <- "themes/catppuccin-mocha.json",
}

/// What the installer never does itself.
pub const LAYOUT_STEPS: &str = "\
Layouts are not touched. If your layout doesn't use the mods yet:
  1. herdr-app do layout.clone --name main --as main-cc   (shipped layouts can't take new blocks)
  2. in ~/.config/herdr-app/layouts/main-cc.json:
     - pane header:         \"header\": {\"content\": {\"mod\": \"pane-pr\"}, ...}
     - any column:          {\"id\": \"attention-badge\", \"type\": \"block\", \"content\": {\"mod\": \"attention-badge\"}, \"size\": {\"px\": 1}}
  3. theme: herdr-app do app.theme --name catppuccin-mocha
Details: README, \"Herdr app mods and themes\".";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    New,
    Unchanged,
    Differs,
    /// The file or its mod folder is a symlink, probably into a checkout:
    /// writing there would change files outside Herdr's home.
    Symlink,
}

#[derive(Debug)]
pub struct Item {
    pub rel: &'static str,
    pub path: PathBuf,
    pub content: &'static [u8],
    pub status: Status,
}

fn is_symlink(p: &Path) -> bool {
    p.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink())
}

/// Compare every embedded file with `home`. Writes nothing.
pub fn plan(home: &Path) -> Result<Vec<Item>> {
    ensure!(
        home.is_dir(),
        "{} does not exist: start the Herdr app once, or pass --dest with an existing directory",
        home.display()
    );
    FILES
        .iter()
        .map(|&(rel, content)| {
            let path = home.join(rel);
            let in_linked_mod = rel.starts_with("mods/") && path.parent().is_some_and(is_symlink);
            let status = match std::fs::read(&path) {
                Ok(old) if old == content => Status::Unchanged,
                _ if in_linked_mod || is_symlink(&path) => Status::Symlink,
                Ok(_) => Status::Differs,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Status::New,
                Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
            };
            Ok(Item { rel, path, content, status })
        })
        .collect()
}

/// Write a new or differing file. Returns the backup of the replaced one.
pub fn apply(item: &Item) -> Result<Option<PathBuf>> {
    let (dir, name) = item.path.parent().zip(item.path.file_name()).context("no file name")?;
    let name = name.to_string_lossy();
    let backup = match item.status {
        Status::Unchanged | Status::Symlink => return Ok(None),
        Status::New => {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
            None
        }
        Status::Differs => Some(back_up(&item.path, dir, &name)?),
    };
    // hidden, so Herdr doesn't reload for the temporary file
    let tmp = dir.join(format!(".{name}.cc-central.tmp"));
    std::fs::write(&tmp, item.content).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, &item.path).with_context(|| format!("writing {}", item.path.display()))?;
    Ok(backup)
}

/// Copy `path` to `<name>.bak-<time>`, never over an earlier backup.
fn back_up(path: &Path, dir: &Path, name: &str) -> Result<PathBuf> {
    let base = format!("{name}.bak-{}", chrono::Local::now().format("%Y%m%d-%H%M%S"));
    let mut backup = dir.join(&base);
    let mut n = 1;
    while backup.symlink_metadata().is_ok() {
        n += 1;
        backup = dir.join(format!("{base}-{n}"));
    }
    std::fs::copy(path, &backup).with_context(|| format!("backing up to {}", backup.display()))?;
    Ok(backup)
}

/// `diff -u` from the installed file to the embedded one; `None` without `diff`.
fn diff(item: &Item) -> Option<String> {
    let mut child = Command::new("diff")
        .arg("-u")
        .arg(&item.path)
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdin = child.stdin.take()?;
    let content = item.content;
    let writer = std::thread::spawn(move || stdin.write_all(content));
    let out = child.wait_with_output().ok()?;
    let _ = writer.join();
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The whole command. Prints every file it creates, replaces or skips.
pub fn run(home: &Path, dry_run: bool) -> Result<()> {
    let items = plan(home)?;
    let count = |s| items.iter().filter(|i| i.status == s).count();
    let (new, differs) = (count(Status::New), count(Status::Differs));
    for item in &items {
        match item.status {
            Status::Unchanged => {}
            Status::Symlink => println!("skipped   {} (symlink, update its target yourself)", item.rel),
            Status::New => {
                if !dry_run {
                    apply(item)?;
                }
                println!("new       {}", item.rel);
            }
            Status::Differs => {
                println!("differs   {}", item.rel);
                if dry_run {
                    print!("{}", diff(item).unwrap_or_default());
                } else if let Some(b) = apply(item)? {
                    println!("          replaced, your version: {}", b.display());
                }
            }
        }
    }
    println!(
        "{}{new} new, {differs} replaced (with backup), {} unchanged, {} skipped in {}",
        if dry_run { "dry run, nothing written: " } else { "" },
        count(Status::Unchanged),
        count(Status::Symlink),
        home.display()
    );
    println!("\n{LAYOUT_STEPS}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::fs;

    struct Tmp(PathBuf);
    impl Tmp {
        fn new(name: &str) -> Self {
            let p = std::env::temp_dir().join(format!("cc-mods-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn statuses(home: &Path, s: Status) -> Vec<&'static str> {
        plan(home).unwrap().iter().filter(|i| i.status == s).map(|i| i.rel).collect()
    }

    fn backups(dir: &Path) -> Vec<PathBuf> {
        let mut v: Vec<_> = fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
        v.retain(|p| p.to_string_lossy().contains(".bak-"));
        v.sort();
        v
    }

    /// A file added to `herdr/` must be added to `FILES` as well.
    #[test]
    fn every_file_in_herdr_is_embedded() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("herdr");
        let mut on_disk = BTreeSet::new();
        for dir in fs::read_dir(&root).unwrap().map(|e| e.unwrap()).filter(|e| e.path().is_dir()) {
            let name = dir.file_name().into_string().unwrap();
            // a mod sits in `<name>/mods/<name>/`, next to its gallery RECIPE.md and preview.png
            let files = if name == "themes" { dir.path() } else { dir.path().join("mods").join(&name) };
            for f in fs::read_dir(files).unwrap() {
                let f = f.unwrap().file_name().into_string().unwrap();
                if f.ends_with(".d.ts") || f.starts_with('.') {
                    continue;
                }
                on_disk.insert(if name == "themes" { format!("themes/{f}") } else { format!("mods/{name}/{f}") });
            }
        }
        let embedded: BTreeSet<_> = FILES.iter().map(|(rel, _)| rel.to_string()).collect();
        assert_eq!(embedded, on_disk);
    }

    #[test]
    fn installs_everything_once() {
        let t = Tmp::new("fresh");
        run(&t.0, false).unwrap();
        for (rel, content) in FILES {
            assert_eq!(fs::read(t.0.join(rel)).unwrap(), *content, "{rel}");
        }
        assert_eq!(statuses(&t.0, Status::Unchanged).len(), FILES.len());
        run(&t.0, false).unwrap();
        assert!(backups(&t.0.join("mods/attention-badge")).is_empty());
        assert!(!t.0.join("layouts").exists());
    }

    #[test]
    fn dry_run_writes_nothing() {
        let t = Tmp::new("dry");
        run(&t.0, true).unwrap();
        assert_eq!(fs::read_dir(&t.0).unwrap().count(), 0);
    }

    #[test]
    fn local_edits_are_backed_up_and_foreign_files_kept() {
        let t = Tmp::new("edit");
        run(&t.0, false).unwrap();
        let dir = t.0.join("mods/attention-badge");
        let foreign = [dir.join("gpui-kit.d.ts"), dir.join("notes.txt"), t.0.join("themes/mine.json")];
        for f in &foreign {
            fs::write(f, "mine").unwrap();
        }
        fs::write(dir.join("main.js"), "edit 1").unwrap();
        assert_eq!(statuses(&t.0, Status::Differs), ["mods/attention-badge/main.js"]);
        run(&t.0, true).unwrap();
        assert_eq!(fs::read_to_string(dir.join("main.js")).unwrap(), "edit 1");
        run(&t.0, false).unwrap();
        // a second edit within the same second must not overwrite the first backup
        fs::write(dir.join("main.js"), "edit 2").unwrap();
        run(&t.0, false).unwrap();
        let mut kept: Vec<_> = backups(&dir).iter().map(|p| fs::read_to_string(p).unwrap()).collect();
        kept.sort();
        assert_eq!(kept, ["edit 1", "edit 2"]);
        assert!(statuses(&t.0, Status::Differs).is_empty());
        for f in &foreign {
            assert_eq!(fs::read_to_string(f).unwrap(), "mine");
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_mods_are_left_alone() {
        let (t, checkout) = (Tmp::new("link"), Tmp::new("checkout"));
        fs::write(checkout.0.join("main.js"), "work in progress").unwrap();
        fs::create_dir_all(t.0.join("mods")).unwrap();
        std::os::unix::fs::symlink(&checkout.0, t.0.join("mods/attention-badge")).unwrap();
        run(&t.0, false).unwrap();
        assert_eq!(fs::read_to_string(checkout.0.join("main.js")).unwrap(), "work in progress");
        assert_eq!(fs::read_dir(&checkout.0).unwrap().count(), 1);
        assert_eq!(statuses(&t.0, Status::Symlink).len(), 3);
    }

    #[test]
    fn missing_home_is_an_error() {
        let t = Tmp::new("missing");
        assert!(run(&t.0.join("nope"), false).is_err());
        assert!(!t.0.join("nope").exists());
    }

    #[test]
    fn diff_shows_the_edited_line() {
        let t = Tmp::new("diff");
        run(&t.0, false).unwrap();
        fs::write(t.0.join("mods/attention-badge/mod.json"), "{ \"mine\": 1 }\n").unwrap();
        let items = plan(&t.0).unwrap();
        let d = diff(items.iter().find(|i| i.status == Status::Differs).unwrap()).unwrap();
        assert!(d.contains("-{ \"mine\": 1 }"), "{d}");
    }
}
