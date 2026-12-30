//! A cell in memory, with a way to make its objects unreadable.

#![allow(dead_code)] // each test binary uses its own part of it

use std::sync::Arc;

use velstra_cloud_model::{
    access::Writer,
    meta::{Meta, Placement, ResourceName},
    resources::{Observed, Resource},
};
use velstra_cloud_store::{Expect, MemoryStore, Store, TypedStore, key_for};

pub const CELL: &str = "cell-1";
pub const GUEST: &str = "projects/p1/instances/i1";

pub fn meta(name: &str) -> Meta {
    Meta::new(
        ResourceName::parse(name).unwrap(),
        Placement::new("eu-central", CELL),
    )
}

pub struct Cell(pub Arc<dyn Store>);

impl Cell {
    pub fn new() -> Self {
        Self(Arc::new(MemoryStore::new()))
    }

    pub fn of<S, T>(&self, kind: &'static str) -> TypedStore<S, T>
    where
        S: serde::Serialize + serde::de::DeserializeOwned + PartialEq + Send + Sync,
        T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + Observed + Send + Sync,
    {
        TypedStore::new(self.0.clone(), CELL, kind)
    }

    pub async fn put<S, T>(&self, kind: &'static str, name: &str, spec: S, status: T)
    where
        S: serde::Serialize + serde::de::DeserializeOwned + PartialEq + Send + Sync,
        T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + Observed + Send + Sync,
    {
        self.of::<S, T>(kind)
            .create(
                &Resource::new(meta(name), spec, status),
                &Writer::controller("test"),
            )
            .await
            .unwrap();
    }

    /// Store an object as it is, whoever may write which part of it.
    pub async fn replace<S, T>(&self, kind: &str, with: &Resource<S, T>)
    where
        S: serde::Serialize,
        T: serde::Serialize,
    {
        let value = serde_json::to_vec(with).unwrap();
        self.overwrite(kind, &with.meta.name.to_string(), value)
            .await;
    }

    /// Put something in its place that this build cannot read.
    pub async fn garble(&self, kind: &str, name: &str) {
        self.overwrite(kind, name, b"{}".to_vec()).await;
    }

    async fn overwrite(&self, kind: &str, name: &str, value: Vec<u8>) {
        let key = key_for(CELL, kind, name);
        let expect = match self.0.get(&key).await.unwrap() {
            Some(entry) => Expect::Revision(entry.revision),
            None => Expect::Absent,
        };
        self.0.put(&key, value, expect).await.unwrap();
    }

    /// Make a stored object one this build cannot read as a whole, and can still
    /// read the rest of.
    pub async fn spoil(&self, kind: &str, name: &str, with: serde_json::Value) {
        let entry = self.0.get(&key_for(CELL, kind, name)).await.unwrap();
        let mut document: serde_json::Value =
            serde_json::from_slice(&entry.expect(name).value).unwrap();
        for (field, value) in with.as_object().unwrap() {
            document["spec"][field] = value.clone();
        }
        self.overwrite(kind, name, serde_json::to_vec(&document).unwrap())
            .await;
    }

    pub async fn read<S, T>(&self, kind: &'static str, name: &str) -> Resource<S, T>
    where
        S: serde::Serialize + serde::de::DeserializeOwned + PartialEq + Send + Sync,
        T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + Observed + Send + Sync,
    {
        self.of::<S, T>(kind).get(name).await.unwrap().expect(name)
    }
}
