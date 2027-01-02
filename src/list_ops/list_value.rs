// SPDX-License-Identifier: AGPL-3.0-only
use std::collections::{vec_deque::Drain, VecDeque};
use std::ops::{Deref, RangeBounds};

#[derive(Clone, Default)]
pub(crate) struct List {
    members: VecDeque<Vec<u8>>,
    payload_bytes: usize,
}

// Only borrow the deque immutably so every mutation updates payload_bytes.
impl Deref for List {
    type Target = VecDeque<Vec<u8>>;

    fn deref(&self) -> &Self::Target {
        &self.members
    }
}

impl From<Vec<Vec<u8>>> for List {
    fn from(members: Vec<Vec<u8>>) -> Self {
        Self {
            payload_bytes: members.iter().map(Vec::len).sum(),
            members: members.into(),
        }
    }
}

impl FromIterator<Vec<u8>> for List {
    fn from_iter<I: IntoIterator<Item = Vec<u8>>>(iter: I) -> Self {
        let mut list = Self::default();
        list.extend(iter);
        list
    }
}

impl Extend<Vec<u8>> for List {
    fn extend<I: IntoIterator<Item = Vec<u8>>>(&mut self, iter: I) {
        self.members.extend(
            iter.into_iter()
                .inspect(|value| self.payload_bytes += value.len()),
        );
    }
}

impl List {
    pub(crate) fn estimated_bytes(&self) -> usize {
        self.payload_bytes + 16 * self.members.len()
    }

    pub(crate) fn push_front(&mut self, value: Vec<u8>) {
        self.payload_bytes += value.len();
        self.members.push_front(value);
    }

    pub(crate) fn push_back(&mut self, value: Vec<u8>) {
        self.payload_bytes += value.len();
        self.members.push_back(value);
    }

    pub(crate) fn pop_front(&mut self) -> Option<Vec<u8>> {
        let value = self.members.pop_front()?;
        self.payload_bytes -= value.len();
        Some(value)
    }

    pub(crate) fn pop_back(&mut self) -> Option<Vec<u8>> {
        let value = self.members.pop_back()?;
        self.payload_bytes -= value.len();
        Some(value)
    }

    pub(super) fn set(&mut self, at: usize, value: Vec<u8>) {
        self.payload_bytes = self.payload_bytes - self.members[at].len() + value.len();
        self.members[at] = value;
    }

    pub(super) fn insert(&mut self, at: usize, value: Vec<u8>) {
        self.payload_bytes += value.len();
        self.members.insert(at, value);
    }

    pub(super) fn remove(&mut self, at: usize) -> Option<Vec<u8>> {
        let value = self.members.remove(at)?;
        self.payload_bytes -= value.len();
        Some(value)
    }

    pub(crate) fn drain(&mut self, range: impl RangeBounds<usize> + Clone) -> Drain<'_, Vec<u8>> {
        self.payload_bytes -= self
            .members
            .range(range.clone())
            .map(Vec::len)
            .sum::<usize>();
        self.members.drain(range)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(list: &List) {
        assert_eq!(
            list.estimated_bytes(),
            list.members
                .iter()
                .map(|member| 16 + member.len())
                .sum::<usize>()
        );
    }

    #[test]
    fn cached_list_size_matches_members_after_every_mutation() {
        let mut list = List::from(vec![vec![1, 2], vec![]]);
        check(&list);
        list.push_front(vec![4; 31]);
        list.push_back(vec![5; 15]);
        check(&list);
        list.set(2, vec![6; 7]);
        list.insert(1, vec![3; 9]);
        check(&list);
        list.remove(1);
        list.extend([vec![1], vec![], vec![2; 90]]);
        check(&list);
        list.drain(1..3);
        check(&list);
        list.pop_back();
        list.pop_front();
        check(&list);
        list.drain(..);
        check(&list);
    }
}
