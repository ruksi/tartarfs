use super::{Cli, ARCHIVE, MOUNT};
use std::collections::{HashMap, HashSet};
use std::env;
use std::ffi::CString;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

/// How many times to kill the program, unless `KILLS` tells it.
const KILLS: u64 = 200;

/// So few that something new often takes a name that was just freed.
const PATHS: [&str; 9] = [
    "a", "b", "c", "one/a", "one/b", "one/c", "two/a", "two/b", "two/c",
];

const DIRECTORIES: [&str; 3] = ["", "one", "two"];

/// How large files are at least. The largest ones aren't always saved together with others.
const SIZES: [u64; 6] = [0, 4_000, 20_000, 300_000, 1_100_000, 2_500_000];

/// A generator of numbers that are the same for the same seed (xorshift).
struct Random(u64);

impl Random {
    fn new(seed: u64) -> Self {
        Random((seed + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15))
    }

    fn below(&mut self, end: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 32) as usize % end
    }

    fn pick<T: Copy>(&mut self, choices: &[T]) -> Option<T> {
        (!choices.is_empty()).then(|| choices[self.below(choices.len())])
    }
}

type Id = usize;

struct Item {
    paths: Vec<&'static str>,
    size: u64,
    /// Open for writing, so syncing a directory leaves it out.
    file: Option<File>,
}

/// Random changes to the files in a directory. No two versions of any files have the same size, so
/// that tells which one it is.
struct Changes<'a> {
    root: &'a Path,
    random: Random,
    items: HashMap<Id, Item>,
    versions: HashMap<u64, (Id, usize)>, // by their sizes
    synced: HashMap<Id, usize>,
    deleted: HashSet<Id>,
    deletion_synced: HashSet<Id>,
    synced_paths: HashSet<&'static str>, // that no change has freed since
    history: String,
}

impl<'a> Changes<'a> {
    /// Start with an archive that has a few files.
    fn new(seed: u64, root: &'a Path) -> io::Result<(Self, Vec<u8>)> {
        let mut changes = Changes {
            root,
            random: Random::new(seed),
            items: HashMap::new(),
            versions: HashMap::new(),
            synced: HashMap::new(),
            deleted: HashSet::new(),
            deletion_synced: HashSet::new(),
            synced_paths: HashSet::new(),
            history: String::new(),
        };
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o755);
        header.set_entry_type(tar::EntryType::Directory);
        header.set_size(0);
        for directory in ["one/", "two/"] {
            builder.append_data(&mut header, directory, io::empty())?;
        }
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o644);
        for (id, path) in ["a", "one/a", "two/a"].into_iter().enumerate() {
            let size = changes.next_size(id);
            header.set_size(size);
            builder.append_data(&mut header, path, &content(id, size)[..])?;
            changes.add(id, path, size, None);
            changes.note_synced(id);
        }
        Ok((changes, builder.into_inner()?))
    }

    fn next_size(&mut self, id: Id) -> u64 {
        let version = self.versions.len() + 1;
        let size = SIZES[self.random.below(SIZES.len())] + version as u64;
        self.versions.insert(size, (id, version));
        size
    }

    fn add(&mut self, id: Id, path: &'static str, size: u64, file: Option<File>) {
        let paths = vec![path];
        self.items.insert(id, Item { paths, size, file });
    }

    fn free_path(&mut self) -> Option<&'static str> {
        let used: HashSet<_> = self.items.values().flat_map(|item| &item.paths).collect();
        let free: Vec<_> = PATHS
            .into_iter()
            .filter(|path| !used.contains(path))
            .collect();
        self.random.pick(&free)
    }

    fn some_item(&mut self) -> Option<Id> {
        let mut ids: Vec<_> = self.items.keys().copied().collect();
        ids.sort_unstable();
        self.random.pick(&ids)
    }

    fn change(&mut self) -> io::Result<()> {
        let (item, free_path) = (self.some_item(), self.free_path());
        match (self.random.below(10), item, free_path) {
            (0..2, _, Some(path)) => self.create(path),
            (2, Some(id), _) => self.resize(id),
            (3, Some(id), _) => self.rewrite(id),
            (4..6, Some(id), _) => self.replace(id),
            (6..8, Some(id), Some(path)) => self.rename(id, path),
            (8, Some(id), Some(path)) => self.link(id, path),
            (9, Some(id), _) => self.delete(id),
            _ => Ok(()),
        }
    }

    fn create(&mut self, path: &'static str) -> io::Result<()> {
        let id = self.versions.len();
        let size = self.next_size(id);
        self.note(format_args!("create {path} with {size}"));
        create(&self.root.join(path), size)?;
        self.add(id, path, size, None);
        Ok(())
    }

    fn resize(&mut self, id: Id) -> io::Result<()> {
        let size = self.next_size(id);
        let path = self.items[&id].paths[0];
        self.note(format_args!("resize {path} to {size}"));
        truncate(&self.root.join(path), size)?;
        self.item(id).size = size;
        Ok(())
    }

    fn rewrite(&mut self, id: Id) -> io::Result<()> {
        let size = self.next_size(id);
        let path = self.items[&id].paths[0];
        self.note(format_args!("write {size} to {path} and sync it"));
        self.item(id).size = size;
        let mut file = File::create(self.root.join(path))?;
        file.write_all(&content(id, size))?;
        file.sync_all()?;
        self.item(id).file = Some(file);
        self.note_synced(id);
        Ok(())
    }

    /// Put a new file in place of another, like many programs do to save something. The other one
    /// can still have other names.
    fn replace(&mut self, id: Id) -> io::Result<()> {
        let paths = &self.items[&id].paths;
        let (position, has_others) = (self.random.below(paths.len()), paths.len() > 1);
        let path = paths[position];
        let new_id = if has_others { self.versions.len() } else { id };
        let size = self.next_size(new_id);
        let new_path = self.root.join("new");
        let is_open = self.random.below(2) == 0;
        self.note(format_args!("replace {path} with {size}, open: {is_open}"));
        create(&new_path, size)?;
        let open = || File::options().write(true).open(&new_path);
        let file = is_open.then(open).transpose()?;
        fs::rename(&new_path, self.root.join(path))?;
        if has_others {
            self.item(id).paths.remove(position);
        }
        self.add(new_id, path, size, file);
        Ok(())
    }

    fn rename(&mut self, id: Id, new_path: &'static str) -> io::Result<()> {
        let path = self.items[&id].paths[0];
        self.note(format_args!("rename {path} to {new_path}"));
        fs::rename(self.root.join(path), self.root.join(new_path))?;
        self.item(id).paths[0] = new_path;
        self.synced_paths.remove(path);
        Ok(())
    }

    fn link(&mut self, id: Id, new_path: &'static str) -> io::Result<()> {
        let path = self.items[&id].paths[0];
        self.note(format_args!("link {path} to {new_path}"));
        fs::hard_link(self.root.join(path), self.root.join(new_path))?;
        self.item(id).paths.push(new_path);
        Ok(())
    }

    fn delete(&mut self, id: Id) -> io::Result<()> {
        let paths = self.items.remove(&id).expect("it exists").paths;
        self.note(format_args!("delete {paths:?}"));
        self.deleted.insert(id);
        self.synced_paths.retain(|path| !paths.contains(path));
        paths
            .iter()
            .try_for_each(|path| fs::remove_file(self.root.join(path)))
    }

    fn sync(&mut self) -> io::Result<()> {
        match (self.random.below(2), self.some_item()) {
            (0, Some(id)) => {
                let path = self.items[&id].paths[0];
                self.note(format_args!("sync {path}"));
                File::open(self.root.join(path))?.sync_all()?;
                self.note_synced(id);
            }
            _ => {
                let directory = DIRECTORIES[self.random.below(DIRECTORIES.len())];
                self.note(format_args!("sync {directory:?}/"));
                File::open(self.root.join(directory))?.sync_all()?;
                let is_inside = |path: &&str| Path::new(path).starts_with(directory);
                let items = self.items.iter();
                let synced: Vec<_> = items
                    .filter(|(_, item)| item.file.is_none() && item.paths.iter().any(is_inside))
                    .map(|(id, _)| *id)
                    .collect();
                synced.into_iter().for_each(|id| self.note_synced(id));
                if directory.is_empty() {
                    self.deletion_synced.extend(&self.deleted);
                }
            }
        }
        Ok(())
    }

    fn item(&mut self, id: Id) -> &mut Item {
        self.items.get_mut(&id).expect("it exists")
    }

    fn note_synced(&mut self, id: Id) {
        let item = &self.items[&id];
        self.synced_paths.extend(&item.paths);
        let (_, version) = self.versions[&item.size];
        self.synced.insert(id, version);
    }

    fn note(&mut self, what: std::fmt::Arguments) {
        writeln!(self.history, "{what}").expect("strings can always grow");
    }

    /// Compare what an archive has to what has to be there.
    fn problems(&self, archive: File) -> io::Result<Vec<String>> {
        let mut problems = Vec::new();
        let mut found = HashMap::new(); // by path, as only the last entry with a path counts
        for entry in tar::Archive::new(archive).entries()? {
            let mut entry = entry?;
            // gaps are in headers about the whole archive
            if entry.header().entry_type().is_pax_global_extensions() {
                continue;
            }
            let path = entry.path()?.into_owned();
            let content = match entry.link_name()? {
                Some(target) => match found.get(&*target) {
                    Some(content) => Rc::clone(content),
                    None => {
                        problems.push(format!("{path:?} links to {target:?}, which isn't there"));
                        continue;
                    }
                },
                None => {
                    let mut content = Vec::new();
                    entry.read_to_end(&mut content)?;
                    Rc::new(content)
                }
            };
            found.insert(path, content);
        }

        let mut ids = HashSet::new();
        // directories have no content, and new files are empty at first
        for (path, content) in found.iter().filter(|(_, content)| !content.is_empty()) {
            let size = content.len() as u64;
            let Some((id, version)) = self.versions.get(&size) else {
                problems.push(format!("{path:?} has {size} bytes, like no version"));
                continue;
            };
            ids.insert(*id);
            if !content.iter().all(|byte| [0, letter(*id)].contains(byte)) {
                problems.push(format!("{path:?} with {size} has something else in it"));
            }
            if self.synced.get(id).is_some_and(|synced| version < synced) {
                problems.push(format!(
                    "{path:?} with {size} is older than what was synced"
                ));
            }
            if self.deletion_synced.contains(id) {
                problems.push(format!("{path:?} with {size} is back"));
            }
        }
        let is_empty = |path: &&&str| found.get(Path::new(path)).is_none_or(|c| c.is_empty());
        let empty = self.synced_paths.iter().filter(is_empty);
        problems.extend(empty.map(|path| format!("nothing is at {path}")));
        let synced = self.synced.keys();
        let missing = synced.filter(|id| !self.deleted.contains(id) && !ids.contains(id));
        problems
            .extend(missing.map(|id| format!("what was {:?} is missing", self.items[id].paths)));
        Ok(problems)
    }
}

fn letter(id: Id) -> u8 {
    b'a' + (id % 26) as u8
}

fn content(id: Id, size: u64) -> Vec<u8> {
    vec![letter(id); size as usize]
}

/// Create a file without opening it.
fn create(path: &Path, size: u64) -> io::Result<()> {
    let c_path = CString::new(path.as_os_str().as_bytes())?;
    match unsafe { libc::mknod(c_path.as_ptr(), libc::S_IFREG | 0o644, 0) } {
        0 => truncate(path, size),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Resize a file without opening it.
fn truncate(path: &Path, size: u64) -> io::Result<()> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    match unsafe { libc::truncate(path.as_ptr(), size as i64) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

fn kill_after_random_changes(seed: u64) -> io::Result<()> {
    let args = [ARCHIVE, MOUNT, "--write"];
    let (_, archive) = Changes::new(seed, Path::new(""))?;
    let mut cli = Cli::start_command(&args, &[MOUNT], &[(ARCHIVE, &archive)], |c| c)?;
    assert!(cli.wait_for_mount()?);
    let mount_path = cli.mount_paths[0].clone();
    let (mut changes, _) = Changes::new(seed, &mount_path)?;

    for _ in 0..changes.random.below(60) {
        match changes.random.below(4) {
            0 => changes.sync()?,
            _ => changes.change()?,
        }
    }
    if changes.random.below(2) == 0 {
        changes.sync()?;
    }
    cli.child.kill()?;
    cli.child.wait()?;

    let archive = File::open(cli.workspace.path().join(ARCHIVE))?;
    let problems = changes.problems(archive)?;
    let history = &changes.history;
    assert!(
        problems.is_empty(),
        "{problems:#?} with seed {seed} after:\n{history}"
    );
    Ok(())
}

#[test]
fn test_kills_lose_nothing_that_was_synced() -> io::Result<()> {
    let kills = env::var("KILLS").map_or(KILLS, |kills| kills.parse().expect("a number"));
    let next_seed = AtomicU64::new(0);
    thread::scope(|scope| {
        let threads = [(); 4].map(|()| {
            scope.spawn(|| loop {
                match next_seed.fetch_add(1, Ordering::Relaxed) {
                    seed if seed < kills => kill_after_random_changes(seed)?,
                    _ => return Ok(()),
                }
            })
        });
        let mut results = threads.into_iter().map(|thread| thread.join());
        results.try_for_each(|result| result.expect("something was lost"))
    })
}
