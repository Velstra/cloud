//! Explicitly configured SSH peers for cold migration of node-local root disks.
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    time::Duration,
};

use serde::Deserialize;
use velstra_cloud_model::disk_id::FILE as ID_FILE;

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
    pub async fn copy(
        &self,
        node: &str,
        instance: &str,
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
        if name.collection() != "instances"
            || !uid.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        {
            return Err(HostError::failed("invalid disk transfer identity"));
        }
        let dir = peer.run_dir.join(crate::hostfs::slug(instance));
        let partial = dir.join(format!("{COPY_BEGINS}{uid}{COPY_ENDS}"));
        let target = dir.join("root.raw");
        let host = format!("{}@{}", peer.user, peer.host);
        let ssh = self.ssh();
        // Seen from there as well, it is one directory: the disk there is this one.
        let leaving = format!("{COPY_BEGINS}{uid}{LEAVES}");
        let _put = Put::beside(source, &leaving)?;
        let is_here = quote(&dir.join(&leaving).display().to_string());
        let copied = dir.join(format!("{COPY_BEGINS}{uid}{IS_COPIED}"));
        let work = async {
            run(
                "ssh",
                ssh.iter()
                    .cloned()
                    .chain([
                        host.clone(),
                        format!(
                            "mkdir -p -- {} && if [ -e {is_here} ]; then echo {} >&2; exit 1; fi",
                            quote(&dir.display().to_string()),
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
                        format!(
                            // While the copy gets its name, no id says which disk it is.
                            "sync -f {0} && rm -f -- {4} && : > {3} && mv -f -- {0} {1} && \
                             printf '%s\\n' {6} > {5} && sync -f {5} && mv -f -- {5} {4} && \
                             sync -f {2}",
                            quote(&partial.display().to_string()),
                            quote(&target.display().to_string()),
                            quote(&dir.display().to_string()),
                            quote(&copied.display().to_string()),
                            quote(&dir.join(ID_FILE).display().to_string()),
                            quote(&dir.join(crate::root_id::DRAFT).display().to_string()),
                            quote(uid)
                        ),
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

const COPY_BEGINS: &str = "root.";
const COPY_ENDS: &str = ".incoming";
/// Says beside a root disk that a move has copied it there.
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
