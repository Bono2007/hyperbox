//! The rename of a label. Gmail has no folders: "Work/2026" is only a name with a `/`, so each
//! label inside needs its new path too, one request for each.
//!
//! The labels inside go first and the label itself last. Until the end its old name is then in
//! the list of the server, which says what is left to do: a second call after a stop needs no
//! other record.

use std::collections::HashSet;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use hyperbox_core::contract::source::RemoteFolder;
use hyperbox_core::contract::{Error, Result};
use hyperbox_core::new_folder;
use tokio::time::Instant;

use crate::GmailSource;
use crate::labels;
use crate::wire::{Label, LabelList};

/// The characters in the complete name of a label.
const MAX_PATH: usize = 225;
/// A list with the old name can arrive this long after the rename.
const SETTLED: Duration = Duration::from_secs(2 * 60);

#[derive(Clone, PartialEq)]
struct Rename {
    id: String,
    old: String,
    new: String,
    done: Option<Instant>,
}

impl Rename {
    /// The new path of a label that is inside the old one.
    fn inside(&self, path: &str) -> Option<String> {
        let rest = path.strip_prefix(&self.old)?.strip_prefix('/')?;
        Some(format!("{}/{rest}", self.new))
    }
}

/// The renames that run, and the ones that an old list can still contradict, in their order.
#[derive(Default)]
pub struct Renames(Mutex<Vec<Rename>>);

impl Renames {
    fn lock(&self) -> MutexGuard<'_, Vec<Rename>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn start(&self, id: &str, old: &str, new: &str) {
        let mut all = self.lock();
        let same = |r: &Rename| r.id == id && r.old == old && r.new == new;
        all.retain(|r| r.done.is_some() || !same(r));
        all.push(Rename {
            id: id.into(),
            old: old.into(),
            new: new.into(),
            done: None,
        });
    }

    fn end(&self, id: &str, done: bool) {
        let mut all = self.lock();
        if done {
            for rename in all.iter_mut().filter(|r| r.id == id && r.done.is_none()) {
                rename.done = Some(Instant::now());
            }
        } else {
            all.retain(|r| r.id != id || r.done.is_some());
        }
    }

    /// Gives the labels their final names. `before` are the renames from before the request: this
    /// list is newer than the ones of them that were done, so it can end them.
    fn finish(&self, before: &[Rename], labels: &mut [Label]) {
        let mut all = self.lock();
        // One that was refused meanwhile never counts.
        let counts = |r: &&Rename| r.done.is_some() || is_in(&all, r);
        let mut known: Vec<Rename> = before.iter().filter(counts).cloned().collect();
        known.extend(all.iter().filter(|r| !is_in(before, r)).cloned());
        let is_settled = |rename: &Rename| {
            let last = known.iter().rfind(|r| r.id == rename.id).unwrap_or(rename);
            let is_new = |l: &Label| l.id == last.id && l.name == last.new;
            labels.iter().any(is_new) && !labels.iter().any(|l| last.inside(&l.name).is_some())
        };
        let settled = |r: &&Rename| before.contains(r) && r.done.is_some() && is_settled(r);
        let settled: Vec<Rename> = known.iter().filter(settled).cloned().collect();
        known.retain(|r| !settled.contains(r));
        all.retain(|r| !settled.contains(r));
        for rename in &known {
            let Some(root) = labels.iter_mut().find(|l| l.id == rename.id) else {
                continue;
            };
            // Another device gave it a third name.
            if root.name != rename.old && root.name != rename.new {
                continue;
            }
            root.name.clone_from(&rename.new);
            for label in labels.iter_mut().filter(|l| is_user(l)) {
                if let Some(path) = rename.inside(&label.name) {
                    label.name = path;
                }
            }
        }
        all.retain(|r| r.done.is_none_or(|done| done.elapsed() < SETTLED));
    }
}

fn is_in(all: &[Rename], rename: &Rename) -> bool {
    let same = |b: &Rename| b.id == rename.id && b.old == rename.old && b.new == rename.new;
    all.iter().any(same)
}

pub(crate) fn is_user(label: &Label) -> bool {
    labels::folder(label).is_some_and(|f| f.role.is_none()) && !labels::is_system_id(&label.id)
}

/// Nothing changes this answer, so a second try has no use.
pub(crate) fn is_final(e: &Error) -> bool {
    matches!(
        e,
        Error::Rejected(_) | Error::NotFound(_) | Error::Invalid(_)
    )
}

impl GmailSource {
    pub(crate) async fn labels(&self) -> Result<Vec<Label>> {
        let list: LabelList = self.api.get(&["labels"], &[]).await?;
        Ok(list.labels)
    }

    pub(crate) async fn list_folders(&self) -> Result<Vec<RemoteFolder>> {
        let before = self.renames.lock().clone();
        let mut labels = self.labels().await?;
        self.renames.finish(&before, &mut labels);
        Ok(labels::listed(&labels))
    }

    pub(crate) async fn rename_label(&self, id: &str, name: &str) -> Result<RemoteFolder> {
        let labels = self.labels().await?;
        let folders: Vec<RemoteFolder> = labels::listed(&labels);
        let target = new_folder::renamable(&folders, id, name)?.clone();
        // A label without the one above it ("Work/2026" without "Work") has the `/` in its name.
        if name.contains('/') && above(name) != above(&target.name) {
            return Err(new_folder::separator("/"));
        }
        let old = labels.iter().find(|l| l.id == id);
        let old = old.map(|l| l.name.clone()).unwrap_or_default();
        let new = labels::path(&folders, target.parent.as_deref(), name);
        let renamed = RemoteFolder {
            name: name.to_owned(),
            ..target.clone()
        };
        if old == new {
            return Ok(renamed);
        }
        let rename = Rename {
            id: id.into(),
            old,
            new,
            done: None,
        };
        check(&labels, &rename)?;

        self.renames.start(id, &rename.old, &rename.new);
        let mut moved = Vec::new();
        let (stop, unsure) = match self.move_all(&rename, labels, &mut moved).await {
            Ok(()) => {
                self.renames.end(id, true);
                return Ok(renamed);
            }
            Err(stop) => stop,
        };
        if is_final(&stop) {
            self.put_back(&moved).await;
        } else if unsure || !moved.is_empty() {
            log::warn!("the rename of a label stopped: {stop}");
            return Ok(target);
        }
        self.renames.end(id, false);
        Err(stop)
    }

    /// `moved` gets the labels inside that have their new path, each with the old one. An error
    /// comes with `true` when a label inside can have changed without an answer.
    async fn move_all(
        &self,
        rename: &Rename,
        mut labels: Vec<Label>,
        moved: &mut Vec<(String, String)>,
    ) -> std::result::Result<(), (Error, bool)> {
        let mut asked = HashSet::new();
        loop {
            // Another device can make a label inside in the meantime, so each round looks again.
            let left = left(&labels, rename, &asked);
            if left.is_empty() {
                break;
            }
            for (label, path) in left {
                // Once for each label: an old list does not make this go on for ever.
                asked.insert(label.id.clone());
                match self.relabel(&label.id, &path).await {
                    Ok(()) => moved.push((label.id, label.name)),
                    Err((Error::NotFound(_), _)) => {}
                    Err(stop) => return Err(stop),
                }
            }
            labels = self.labels().await.map_err(|e| (e, false))?;
        }
        let root = self.relabel(&rename.id, &rename.new).await;
        // Without an answer, the next list says it. Nothing inside is left.
        root.map_err(|(e, _)| (e, false))?;
        // The last ones, made while the label itself got its name. The rename is done, so this
        // does not stop it.
        let labels = self.labels().await.unwrap_or_default();
        for (label, path) in left(&labels, rename, &asked) {
            if let Err((e, _)) = self.relabel(&label.id, &path).await {
                log::warn!("a label inside keeps its old path: {e}");
            }
        }
        Ok(())
    }

    /// Gives one label its complete name. An error comes with `true` when nobody knows if Gmail
    /// did it.
    async fn relabel(&self, id: &str, path: &str) -> std::result::Result<(), (Error, bool)> {
        let change = serde_json::json!({ "name": path });
        let refusal = match self.api.patch_unread(&["labels", id], &change).await {
            Ok(()) => return Ok(()),
            Err(e) if is_final(&e) => return Err((new_folder::refused_name(e), false)),
            Err(e @ Error::Auth(_)) => return Err((e, false)),
            Err(e) => e,
        };
        match self.labels().await {
            Ok(labels) if labels.iter().any(|l| l.id == id && l.name == path) => Ok(()),
            Ok(_) => Err((refusal, false)),
            Err(_) => Err((refusal, true)),
        }
    }

    async fn put_back(&self, moved: &[(String, String)]) {
        for (id, path) in moved {
            if let Err((e, _)) = self.relabel(id, path).await {
                log::warn!("a label keeps the new path after a refusal: {e}");
            }
        }
    }
}

fn above(name: &str) -> Option<&str> {
    name.rsplit_once('/').map(|(above, _)| above)
}

/// The labels inside with their old path, and the new path of each.
fn left(labels: &[Label], rename: &Rename, asked: &HashSet<String>) -> Vec<(Label, String)> {
    let user = labels.iter().filter(|l| is_user(l));
    let left = user.filter(|l| !asked.contains(&l.id));
    left.filter_map(|l| Some((l.clone(), rename.inside(&l.name)?)))
        .collect()
}

/// All new paths, before the first change.
fn check(labels: &[Label], rename: &Rename) -> Result<()> {
    let inside: Vec<String> = labels
        .iter()
        .filter(|l| is_user(l))
        .filter_map(|l| rename.inside(&l.name))
        .collect();
    let paths = || std::iter::once(&rename.new).chain(&inside);
    if paths().any(|path| path.chars().count() > MAX_PATH) {
        let message = format!("The path of a label can have at most {MAX_PATH} characters.");
        return Err(Error::Rejected(message));
    }
    let moves = |l: &&Label| l.id == rename.id || rename.inside(&l.name).is_some();
    let others = labels.iter().filter(|l| is_user(l) && !moves(l));
    let taken: HashSet<String> = others.map(|l| l.name.to_lowercase()).collect();
    if paths().any(|path| taken.contains(&path.to_lowercase())) {
        return Err(Error::Rejected(new_folder::EXISTS.into()));
    }
    Ok(())
}
