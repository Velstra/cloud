//! Explicitly configured SSH peers for cold migration of node-local root disks.
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    time::Duration,
};

use serde::Deserialize;

use crate::host::{HostError, Result};

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub identity_file: PathBuf,
    pub known_hosts_file: PathBuf,
    pub peers: BTreeMap<String, Peer>,
}
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Peer {
    pub host: String,
    pub user: String,
    pub run_dir: PathBuf,
}
impl Config {
    pub fn read(path: &Path) -> Result<Self> {
        let config: Self = serde_json::from_slice(&std::fs::read(path)?)
            .map_err(|e| HostError::failed(format!("disk transfer configuration: {e}")))?;
        for peer in config.peers.values() {
            if peer.host.is_empty()
                || peer.host.starts_with('-')
                || !peer
                    .host
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || ".-:".contains(c))
                || peer.user.is_empty()
                || peer.user.starts_with('-')
                || !peer
                    .user
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "_-".contains(c))
                || !peer.run_dir.is_absolute()
            {
                return Err(HostError::failed(
                    "disk transfer peers require a host, SSH user and absolute run directory",
                ));
            }
        }
        for file in [&config.identity_file, &config.known_hosts_file] {
            if !file.is_file() {
                return Err(HostError::failed(format!(
                    "{} is not a file",
                    file.display()
                )));
            }
        }
        Ok(config)
    }
    fn ssh(&self) -> Vec<String> {
        vec![
            "-i".into(),
            self.identity_file.display().to_string(),
            "-oBatchMode=yes".into(),
            "-oStrictHostKeyChecking=yes".into(),
            format!("-oUserKnownHostsFile={}", self.known_hosts_file.display()),
            "-oConnectTimeout=10".into(),
        ]
    }
    /// Copy the root disk of this guest, whose uid is `guest`, for the move `uid`.
    pub async fn copy(
        &self,
        node: &str,
        instance: &str,
        guest: &str,
        uid: &str,
        source: &Path,
        timeout: u32,
    ) -> Result<()> {
        let peer = self
            .peers
            .get(node)
            .ok_or_else(|| HostError::failed("destination has no configured disk-transfer peer"))?;
        let name = velstra_cloud_model::meta::ResourceName::parse(instance)
            .map_err(|e| HostError::failed(e.to_string()))?;
        let is_uid = |uid: &str| {
            !uid.is_empty() && uid.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        };
        if name.collection() != "instances" || !is_uid(uid) || !is_uid(guest) {
            return Err(HostError::failed("invalid disk transfer identity"));
        }
        let dir = peer.run_dir.join(crate::hostfs::slug(instance));
        let partial = dir.join(format!("{COPY_BEGINS}{uid}{COPY_ENDS}"));
        let remote_dir = dir.display().to_string();
        let host = format!("{}@{}", peer.user, peer.host);
        let ssh = self.ssh();
        // Seen from there as well, it is one directory: the disk there is this one.
        let leaving = format!("{COPY_BEGINS}{uid}{LEAVES}");
        let _put = Put::beside(source, &leaving)?;
        let is_here = quote(&dir.join(&leaving).display().to_string());
        let work = async {
            run(
                "ssh",
                ssh.iter()
                    .cloned()
                    .chain([
                        host.clone(),
                        format!(
                            "mkdir -p -- {} && if [ -e {is_here} ]; then echo {} >&2; exit 1; fi",
                            quote(&remote_dir),
                            quote(ONE_DIRECTORY)
                        ),
                    ])
                    .collect(),
            )
            .await?;
            let remote_shell = std::iter::once("ssh".to_string())
                .chain(ssh.iter().map(|s| quote(s)))
                .collect::<Vec<_>>()
                .join(" ");
            // No --inplace: a partial transfer must never replace the bootable disk.
            run(
                "rsync",
                vec![
                    "--sparse".into(),
                    "--checksum".into(),
                    "--protect-args".into(),
                    "--timeout=30".into(),
                    "-e".into(),
                    remote_shell,
                    "--".into(),
                    source.display().to_string(),
                    format!("{host}:{}", partial.display()),
                ],
            )
            .await?;
            run(
                "ssh",
                ssh.iter()
                    .cloned()
                    .chain([
                        host,
                        // The login shell there need not be one that reads this.
                        ["sh", "-c", GIVE_THE_NAME, "sh", &remote_dir, uid, guest]
                            .map(quote)
                            .join(" "),
                    ])
                    .collect(),
            )
            .await
        };
        tokio::time::timeout(Duration::from_secs(u64::from(timeout.max(1))), work)
            .await
            .map_err(|_| {
                HostError::failed("local disk transfer timed out; the source retains ownership")
            })??;
        // Only now, and before the guest is handed over: without it this disk stays.
        let sent = source.with_file_name(format!("{COPY_BEGINS}{uid}{IS_SENT}"));
        tokio::task::spawn_blocking(move || write_down(&sent))
            .await
            .map_err(|e| HostError::failed(e.to_string()))?
    }
}

/// What is done there once the copy is whole, with the directory, the uid of the move and
/// that of the guest: it becomes `root.raw`.
///
/// Another `root.raw` may be there. An old copy of this guest's disk is replaced. That is one
/// whose id was given to this guest (`<guest>.<node>`), or is that of a move of which
/// `root.<move>.copied` says that it was this guest's. Anything else gets another name and is
/// kept, with its id, also when its id cannot be read.
///
/// The id of the copy is written while no `root.raw` is there, so that it is never beside
/// another disk. Wherever this ends, doing it again sets nothing of this guest aside.
const GIVE_THE_NAME: &str = r#"set -eu
cd -- "$1"
sync -f "root.$2.incoming"
if [ -e root.raw ] || [ -L root.raw ]; then
  id=$(head -c 300 root.id 2>/dev/null) || id=
  by=${id%%.*}
  is_old=
  if [ -n "$by" ]; then
    if [ "$by" = "$2" ] || [ "$by" = "$3" ]; then is_old=1; fi
    of=$(cat "root.$by.copied" 2>/dev/null) || of=
    if [ "$of" = "$3" ]; then is_old=1; fi
  fi
  if [ -n "$is_old" ]; then
    rm -f -- root.raw
  else
    n=0
    while [ -e "set-aside.$2.$n.raw" ] || [ -L "set-aside.$2.$n.raw" ]; do n=$((n+1)); done
    if [ -e root.id ]; then cp -- root.id "set-aside.$2.$n.id"; fi
    mv -- root.raw "set-aside.$2.$n.raw"
  fi
  sync -f .
fi
printf '%s\n' "$3" > "root.$2.copied"
printf '%s\n' "$2" > root.id.new
sync -f root.id.new
mv -f -- root.id.new root.id
sync -f .
mv -f -- "root.$2.incoming" root.raw
sync -f .
"#;

/// Whether this is the name of a disk, or of its id, that a copy did not replace.
pub(crate) fn is_set_aside(file: &str) -> bool {
    file.starts_with("set-aside.")
}

const COPY_BEGINS: &str = "root.";
const COPY_ENDS: &str = ".incoming";
/// Says beside a root disk that a move has copied it there, and of which guest it was.
const IS_COPIED: &str = ".copied";
/// Says beside a root disk that a move has copied it from there, and the copy is whole.
const IS_SENT: &str = ".sent";
/// Says beside a root disk that a move is copying it from there.
const LEAVES: &str = ".leaving";
const ONE_DIRECTORY: &str = "both nodes keep their guests in one directory, so there is nothing \
                             to copy; set VELSTRA_SHARED_STATE=1 on both and ask for the move again";

/// What a directory of a guest has of its root disk.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiskHere {
    /// The disk itself, and not only a copy that has not come to its end.
    pub is_whole: bool,
    /// The uids of the moves that have copied it here.
    pub copied_by: BTreeSet<String>,
    /// The uids of the moves that have copied it from here, and since when it has not
    /// been written to.
    pub sent_by: BTreeSet<String>,
}

impl DiskHere {
    /// `None` when these names are of nothing of a disk.
    pub fn among<'a>(disk: &str, files: impl Iterator<Item = &'a str>) -> Option<Self> {
        let (mut here, mut is_some) = (Self::default(), false);
        for file in files {
            here.is_whole |= file == disk;
            let middle = |ends| file.strip_prefix(COPY_BEGINS)?.strip_suffix(ends);
            is_some |= file == disk || middle(COPY_ENDS).is_some();
            here.copied_by.extend(middle(IS_COPIED).map(str::to_string));
            here.sent_by.extend(middle(IS_SENT).map(str::to_string));
        }
        is_some.then_some(here)
    }

    /// Whether it was brought here by this move, as a whole or in part.
    pub fn is_copy_of(&self, uid: &str) -> bool {
        !self.is_whole || self.copied_by.contains(uid)
    }
}

/// Keep of the moves that have copied this disk from here those that have done so since
/// it was last written to. What the guest wrote after that, no other node has.
pub(crate) fn drop_outdated(here: &mut DiskHere, dir: &Path, disk: &str) -> std::io::Result<()> {
    if here.sent_by.is_empty() || !here.is_whole {
        return Ok(());
    }
    let written = std::fs::metadata(dir.join(disk))?.modified()?;
    let mut current = BTreeSet::new();
    for uid in &here.sent_by {
        let sent = dir.join(format!("{COPY_BEGINS}{uid}{IS_SENT}"));
        if std::fs::metadata(sent)?.modified()? >= written {
            current.insert(uid.clone());
        }
    }
    here.sent_by = current;
    Ok(())
}

/// Make this file anew, so that it is there after a power failure as well.
fn write_down(file: &Path) -> Result<()> {
    use std::io::Write;
    let mut made = std::fs::File::create(file)?;
    made.write_all(b"copied\n")?;
    made.sync_all()?;
    if let Some(dir) = file.parent() {
        std::fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

/// A file that is there for as long as a copy takes.
struct Put(PathBuf);

impl Put {
    fn beside(disk: &Path, name: &str) -> Result<Self> {
        let file = disk.with_file_name(name);
        std::fs::File::create(&file)?.sync_all()?;
        Ok(Self(file))
    }
}

impl Drop for Put {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}
async fn run(program: &str, args: Vec<String>) -> Result<()> {
    let result = tokio::process::Command::new(program)
        .args(args)
        .kill_on_drop(true)
        .output()
        .await?;
    if result.status.success() {
        Ok(())
    } else {
        Err(HostError::failed(format!(
            "{program} failed: {}",
            String::from_utf8_lossy(&result.stderr).trim()
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The script, ended before this line if one is given. Whether it came to its end.
    fn gives_the_name(dir: &Path, cut: Option<usize>) -> bool {
        let mut lines: Vec<&str> = GIVE_THE_NAME.lines().collect();
        if let Some(cut) = cut {
            lines.insert(cut, "exit 1");
        }
        let script = lines.join("\n");
        let there = dir.display().to_string();
        let args = ["-c", &script, "sh", &there, "move", "guest"];
        let done = std::process::Command::new("sh").args(args).status();
        done.unwrap().success()
    }

    /// Cut off anywhere and done again, it ends as if nothing had happened, and no id is
    /// beside a disk that is not its own in between.
    #[test]
    fn a_copy_that_was_cut_off_on_its_way_to_its_name_gets_it_with_the_next_try() {
        for (id, is_kept) in [("guest.node-b", false), ("another.node-b", true)] {
            for cut in 1..=GIVE_THE_NAME.lines().count() {
                let root = tempfile::tempdir().unwrap();
                let dir = root.path();
                let read = |file: &str| std::fs::read_to_string(dir.join(file)).ok();
                std::fs::write(dir.join("root.raw"), "old").unwrap();
                std::fs::write(dir.join("root.id"), id).unwrap();
                std::fs::write(dir.join("root.move.incoming"), "new").unwrap();
                gives_the_name(dir, Some(cut));
                let case = format!("{id}, cut off before line {cut}");
                let said = read("root.id").expect("there is always an id");
                match read("root.raw").as_deref() {
                    Some("old") => assert_eq!(said, id, "{case}"),
                    Some(_) => assert_eq!(said, "move\n", "{case}"),
                    None => {}
                }
                // The next try copies it again.
                std::fs::write(dir.join("root.move.incoming"), "new").unwrap();
                assert!(gives_the_name(dir, None), "{case}");
                assert_eq!(read("root.raw").as_deref(), Some("new"), "{case}");
                assert_eq!(read("root.id").as_deref(), Some("move\n"), "{case}");
                let kept: Vec<String> = std::fs::read_dir(dir)
                    .unwrap()
                    .map(|file| file.unwrap().file_name().into_string().unwrap())
                    .filter(|file| is_set_aside(file) && file.ends_with(".raw"))
                    .collect();
                assert_eq!(kept.len(), usize::from(is_kept), "{case}: {kept:?}");
                if let Some(kept) = kept.first() {
                    assert_eq!(read(kept).as_deref(), Some("old"), "{case}");
                }
            }
        }
    }
}
