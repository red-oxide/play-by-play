// SPDX-FileCopyrightText: 2027 Chris Palmer
// SPDX-License-Identifier: AGPL-3.0-only

//! Device tokens, and pairing by a short code.
//!
//! A new device asks to pair and shows the code it gets. Someone approves it
//! with `pbp approve` or from an admin's device, and the new device
//! then collects its token, once. Only hashes of tokens are stored; requests are
//! kept in memory for ten minutes.

use std::{
    net::IpAddr,
    sync::{Mutex, MutexGuard, PoisonError},
};

use sha2::{Digest, Sha256};

use crate::{
    model::{NewDevice, PairStart, Pairing},
    scan::hex,
};

pub const EXPIRES_IN: i64 = 10 * 60;
/// Most requests waiting at once, and from one address, so that a stranger can't
/// fill up the list.
const MOST: usize = 50;
const MOST_EACH: usize = 3;
/// No 0/O or 1/I, so codes survive being read aloud.
const LETTERS: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).expect("the system has random numbers");
    bytes
}

pub fn new_token() -> String {
    hex(&random::<32>())
}

pub fn hash(token: &str) -> String {
    hex(&Sha256::digest(token.as_bytes()))
}

/// A name of 1 to 40 characters, none of them control characters.
pub fn device_name(name: &str) -> Option<String> {
    let name = name.trim();
    let valid = (1..=40).contains(&name.chars().count()) && !name.chars().any(char::is_control);
    valid.then(|| name.to_owned())
}

/// What one client has: an IPv4 address, or the first half of an IPv6 one, as most
/// have every address with theirs.
fn network(address: IpAddr) -> IpAddr {
    match address.to_canonical() {
        IpAddr::V6(v6) => IpAddr::V6((v6.to_bits() & !u128::from(u64::MAX)).into()),
        v4 @ IpAddr::V4(_) => v4,
    }
}

fn tidy(code: &str) -> String {
    code.chars()
        .filter(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_uppercase()
}

struct Request {
    code: String,
    name: String,
    poll_id: String,
    asked: i64,
    approved: Option<NewDevice>,
    from: Option<IpAddr>,
}

#[derive(Default)]
pub struct Pairings(Mutex<Vec<Request>>);

pub enum Poll {
    Waiting,
    Approved(NewDevice),
    /// Never asked for, expired, refused, or collected.
    Gone,
}

impl Pairings {
    fn current(&self, now: i64) -> MutexGuard<'_, Vec<Request>> {
        let mut requests = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        requests.retain(|r| now - r.asked < EXPIRES_IN);
        requests
    }

    /// None when too many are waiting.
    pub fn start(&self, name: String, from: Option<IpAddr>, now: i64) -> Option<PairStart> {
        let from = from.map(network);
        let mut requests = self.current(now);
        let same = requests
            .iter()
            .filter(|r| r.from == from && r.approved.is_none());
        if requests.len() >= MOST || (from.is_some() && same.count() >= MOST_EACH) {
            return None;
        }
        let letters = random::<6>().map(|b| LETTERS[usize::from(b) % LETTERS.len()] as char);
        let code: String = letters.iter().collect();
        let code = format!("{}-{}", &code[..3], &code[3..]);
        let poll_id = new_token();
        requests.push(Request {
            code: code.clone(),
            name,
            poll_id: poll_id.clone(),
            asked: now,
            approved: None,
            from,
        });
        Some(PairStart {
            code,
            poll_id,
            expires_in: EXPIRES_IN,
        })
    }

    pub fn poll(&self, poll_id: &str, now: i64) -> Poll {
        let mut requests = self.current(now);
        let Some(at) = requests.iter().position(|r| r.poll_id == poll_id) else {
            return Poll::Gone;
        };
        if requests[at].approved.is_none() {
            return Poll::Waiting;
        }
        requests
            .swap_remove(at)
            .approved
            .map_or(Poll::Gone, Poll::Approved)
    }

    pub fn waiting(&self, now: i64) -> Vec<Pairing> {
        let requests = self.current(now);
        let waiting = requests.iter().filter(|r| r.approved.is_none());
        waiting
            .map(|r| Pairing {
                code: r.code.clone(),
                name: r.name.clone(),
            })
            .collect()
    }

    /// Approves a code for a user, storing the device with `add` (its name and
    /// token). None when no such code is waiting.
    pub fn approve<E>(
        &self,
        code: &str,
        user: &str,
        now: i64,
        add: impl FnOnce(&str, &str) -> Result<(), E>,
    ) -> Result<Option<String>, E> {
        let mut requests = self.current(now);
        let code = tidy(code);
        let waiting = |r: &&mut Request| tidy(&r.code) == code && r.approved.is_none();
        let Some(request) = requests.iter_mut().find(waiting) else {
            return Ok(None);
        };
        let token = new_token();
        add(&request.name, &token)?;
        let name = request.name.clone();
        request.approved = Some(NewDevice {
            name: name.clone(),
            user: user.to_owned(),
            token,
        });
        Ok(Some(name))
    }

    pub fn refuse(&self, code: &str, now: i64) -> bool {
        let mut requests = self.current(now);
        let before = requests.len();
        requests.retain(|r| tidy(&r.code) != tidy(code));
        requests.len() < before
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_is_collected_once() {
        let pairings = Pairings::default();
        let start = pairings.start("Phone".into(), None, 0).unwrap();
        assert!(matches!(pairings.poll(&start.poll_id, 1), Poll::Waiting));
        let typed = start.code.to_lowercase().replace('-', " ");
        let ok = |_: &str, _: &str| Ok::<_, ()>(());
        assert_eq!(
            pairings.approve(&typed, "chris", 2, ok),
            Ok(Some("Phone".into()))
        );
        assert_eq!(pairings.approve(&typed, "anna", 2, ok), Ok(None));
        assert!(matches!(pairings.poll(&start.poll_id, 3), Poll::Approved(d) if d.user == "chris"));
        assert!(matches!(pairings.poll(&start.poll_id, 3), Poll::Gone));
    }

    #[test]
    fn requests_expire_and_are_limited() {
        let pairings = Pairings::default();
        for _ in 0..MOST {
            assert!(pairings.start("x".into(), None, 0).is_some());
        }
        assert!(pairings.start("x".into(), None, 0).is_none());
        let start = pairings.start("x".into(), None, EXPIRES_IN).unwrap();
        assert_eq!(pairings.waiting(EXPIRES_IN).len(), 1);
        assert!(pairings.refuse(&start.code, EXPIRES_IN));
    }

    #[test]
    fn one_client_cant_take_every_place() {
        let pairings = Pairings::default();
        let from = |address: &str| pairings.start("x".into(), Some(address.parse().unwrap()), 0);
        for host in 1..=3 {
            assert!(from(&format!("2001:db8::{host}")).is_some());
        }
        assert!(from("2001:db8::ffff").is_none());
        assert!(from("2001:db8:0:1::1").is_some());
        for _ in 0..3 {
            assert!(from("192.0.2.1").is_some());
        }
        assert!(from("::ffff:192.0.2.1").is_none());
        assert!(from("192.0.2.2").is_some());
    }
}
