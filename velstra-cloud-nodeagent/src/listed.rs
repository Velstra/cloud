//! A list, and what it had to leave out.
//!
//! An agent takes away what is no longer there. So it matters to it whether an
//! object is gone or is there and could not be read: one object written under a
//! shape this build does not understand is left out of a list, by the API and
//! by the store alike, and a list that is merely shorter says "gone".
//!
//! Every list an agent reads is therefore a [`Listed`]: the objects, and the
//! those that belong among them and could not be read, as far as they can be made
//! out. What follows from one of those is in [`velstra_cloud_model::unread`].

use std::ops::Deref;

use velstra_cloud_model::unread::Unread;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listed<T> {
    pub items: Vec<T>,
    /// Objects that exist and are not in `items`.
    pub unreadable: Vec<Unread>,
}

impl<T> Listed<T> {
    pub fn new(items: Vec<T>, unreadable: Vec<Unread>) -> Self {
        Self { items, unreadable }
    }

    pub fn leaves_out(&self, name: &str) -> bool {
        self.unreadable.iter().any(|u| u.name == name)
    }

    /// Whether everything there was could be read.
    pub fn is_whole(&self) -> bool {
        self.unreadable.is_empty()
    }
}

impl<T> Default for Listed<T> {
    fn default() -> Self {
        Self::new(Vec::new(), Vec::new())
    }
}

impl<T> From<Vec<T>> for Listed<T> {
    fn from(items: Vec<T>) -> Self {
        Self::new(items, Vec::new())
    }
}

impl<T> FromIterator<T> for Listed<T> {
    fn from_iter<I: IntoIterator<Item = T>>(items: I) -> Self {
        items.into_iter().collect::<Vec<_>>().into()
    }
}

impl<T> Deref for Listed<T> {
    type Target = Vec<T>;

    fn deref(&self) -> &Vec<T> {
        &self.items
    }
}

impl<T> IntoIterator for Listed<T> {
    type Item = T;
    type IntoIter = std::vec::IntoIter<T>;

    fn into_iter(self) -> Self::IntoIter {
        self.items.into_iter()
    }
}

impl<'a, T> IntoIterator for &'a Listed<T> {
    type Item = &'a T;
    type IntoIter = std::slice::Iter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.items.iter()
    }
}
