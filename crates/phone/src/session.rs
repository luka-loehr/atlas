//! One short critical section admits each operation. USB I/O never holds the
//! lock. Recording has its own slot so the same lease can operate the phone.
use crate::{
    Device,
    adb::{Adb, Bridge, Connection, Target},
    api::{Error, Result},
};
use axum::http::StatusCode;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tokio::time::{Duration, Instant};

struct Lease {
    owner: usize,
    until: Instant,
}

#[derive(Default)]
struct Session {
    connection: Connection,
    bridge: Option<Bridge>,
    lease: Option<Lease>,
    busy: bool,
    recording: bool,
}

impl Session {
    fn remaining(&self) -> Option<(usize, Duration)> {
        let l = self.lease.as_ref()?;
        l.until
            .checked_duration_since(Instant::now())
            .filter(|t| !t.is_zero())
            .map(|t| (l.owner, t))
    }

    fn idle(&self) -> bool {
        !self.busy && !self.recording
    }
}

pub struct Phone {
    pub device: Device,
    state: Mutex<Session>,
}

pub struct Permit {
    pub phone: Arc<Phone>,
    owner: usize,
    bridge: Bridge,
    recording: bool,
}

impl Permit {
    // Recheck the live lease after receiving a potentially slow upload.
    pub fn target(&self, adb: &Adb) -> Result<Target<'_>> {
        let state = self.phone.state.lock().unwrap();
        if adb.bridge() != Some(self.bridge)
            || state.bridge != Some(self.bridge)
            || !state.remaining().is_some_and(|(who, _)| who == self.owner)
        {
            return Err(Error(
                StatusCode::CONFLICT,
                "phone lease expired or bridge changed",
            ));
        }
        Ok(Target {
            serial: &self.phone.device.serial,
            bridge: self.bridge,
        })
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut state = self.phone.state.lock().unwrap();
        if self.recording {
            state.recording = false
        } else {
            state.busy = false
        }
    }
}

fn conflict() -> Error {
    Error(StatusCode::CONFLICT, "phone lease or operation is in use")
}

impl Phone {
    pub fn new(device: Device) -> Self {
        Self {
            device,
            state: Mutex::new(Session::default()),
        }
    }

    pub fn observe(&self, connection: Connection, bridge: Option<Bridge>) {
        let mut state = self.state.lock().unwrap();
        if state.connection != connection || state.bridge != bridge {
            state.bridge = bridge;
            state.connection = connection;
            // A lease granted before reconnect must not operate a new transport.
            state.lease = None;
        }
    }

    fn info(&self, state: &Session, owner: usize) -> Value {
        let lease = state.remaining();
        json!({
            "name":self.device.name,"status":state.connection.status(),
            "packages":self.device.packages,
            "leased_by_me":lease.is_some_and(|(who,_)|who==owner),
            "lease_seconds":lease.map_or(0,|(_,d)| d.as_millis().div_ceil(1000)),
            "recording":state.recording,"busy":state.busy
        })
    }

    pub fn detail(&self, owner: usize) -> Value {
        self.info(&self.state.lock().unwrap(), owner)
    }

    pub fn lease(&self, owner: usize, seconds: u64) -> Result<Value> {
        if !(1..=900).contains(&seconds) {
            return Err(Error::invalid("lease seconds must be 1..900"));
        }
        let mut state = self.state.lock().unwrap();
        state.connection.transport()?;
        let same = state.remaining().is_some_and(|(who, _)| who == owner);
        if !same && (state.remaining().is_some() || !state.idle()) {
            return Err(conflict());
        }
        let until = Instant::now() + Duration::from_secs(seconds);
        if state.recording && state.lease.as_ref().is_some_and(|l| until < l.until) {
            return Err(Error::invalid("cannot shorten a lease while recording"));
        }
        state.lease = Some(Lease { owner, until });
        Ok(self.info(&state, owner))
    }

    pub fn release(&self, owner: usize) -> Result<Value> {
        let mut state = self.state.lock().unwrap();
        if !state.idle() || state.remaining().is_some_and(|(who, _)| who != owner) {
            return Err(conflict());
        }
        state.lease = None;
        Ok(self.info(&state, owner))
    }

    pub fn admit(self: &Arc<Self>, owner: usize, record: Option<u64>) -> Result<Permit> {
        let mut state = self.state.lock().unwrap();
        state.connection.transport()?;
        let bridge = state.bridge.ok_or_else(conflict)?;
        let (_, remaining) = state
            .remaining()
            .filter(|(who, _)| *who == owner)
            .ok_or(Error(StatusCode::CONFLICT, "acquire a lease first"))?;
        if let Some(seconds) = record {
            if state.recording {
                return Err(conflict());
            }
            if remaining < Duration::from_secs(seconds + 2) {
                return Err(Error(
                    StatusCode::CONFLICT,
                    "renew lease for recording plus two seconds",
                ));
            }
            state.recording = true;
        } else {
            if state.busy {
                return Err(conflict());
            }
            state.busy = true;
        }
        Ok(Permit {
            phone: self.clone(),
            owner,
            bridge,
            recording: record.is_some(),
        })
    }
}
