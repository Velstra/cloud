//! The resource model, the access rules, and the decisions — all pure.
//!
//! Nothing in this crate touches a store, a socket or a clock beyond reading
//! the time for a timestamp. That is deliberate: the parts of a cloud platform
//! that are hard to get right are decisions, and decisions that need a cluster
//! to test are decisions that get tested once and then trusted forever.
//!
//! Start with [`meta`] for the three invariants everything else follows from.

pub mod access;
pub mod allowance;
pub mod assignment;
pub mod audit;
pub mod authz;
pub mod backup;
pub mod capture;
pub mod carried;
pub mod ceph;
pub mod console;
pub mod cpu;
pub mod disk_id;
pub mod disk_image;
pub mod enrollment;
pub mod filtering;
pub mod giving_up;
pub mod ha;
pub mod handover;
pub mod hierarchy;
pub mod holdings;
pub mod hypervisor;
pub mod idempotency;
pub mod identity;
pub mod images;
pub mod installed;
pub mod internet;
pub mod ipam;
pub mod letting_go;
pub mod limit;
pub mod loadbalancer;
pub mod maintenance;
pub mod mask;
pub mod members;
pub mod meta;
pub mod migration;
pub mod migration_record;
pub mod network;
pub mod numbers;
pub mod pci;
pub mod place;
pub mod public;
pub mod reach;
pub mod reconcile;
pub mod recovery;
pub mod references;
pub mod release;
pub mod resources;
pub mod rollout;
pub mod room;
pub mod root_disk;
pub mod routing;
pub mod security;
pub mod segments;
pub mod share;
pub mod storage;
pub mod throttle;
pub mod unread;
pub mod usage;

pub use access::{WriteRefused, Writer};
pub use meta::{Condition, ConditionStatus, Meta, Placement, ResourceName, Revision, Timestamp};
pub use network::Cidr;
pub use resources::{Observed, Resource};
pub use unread::{Told, Unread};
