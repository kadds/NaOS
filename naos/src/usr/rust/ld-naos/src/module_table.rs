//! Reference transitions for the process-local module table.
//!
//! The caller serializes transitions. Mapping, callbacks, and waiting are
//! the caller's responsibility and happen outside the table lock.

use naos_sys::loader::{Error, ImageId, Module, ModuleInfo, ModuleState, Outcome, Stage};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ImageKey {
    pub source_domain: u64,
    pub image_id: ImageId,
    pub runtime_set: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Instance {
    pub slot: usize,
    pub(crate) serial: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Reference {
    Handle(Module),
    Dependency(Instance),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Request {
    Handle,
    Dependency,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Open {
    Load(Instance),
    Wait(Instance),
    Retiring,
    Ready(Reference),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Wait {
    Pending,
    Ready(Reference),
    Failed(Outcome),
    FailedRetiring(Outcome, Instance),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CookieRelease {
    Invalid,
    Retained,
    Retired(Instance),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum State {
    Loading {
        owner: i64,
        blocked_on: Option<Instance>,
        waiters: u32,
        pins: u32,
    },
    Live {
        opened: u32,
        dependents: u32,
        waiting: u32,
        pins: u32,
    },
    Failed {
        waiters: u32,
        error: Outcome,
    },
    FailedPinned {
        waiters: u32,
        pins: u32,
        error: Outcome,
    },
    Retiring,
    ReleasePending,
}

struct Record<T> {
    key: ImageKey,
    soname: Option<Soname>,
    serial: u64,
    token: Module,
    resident: bool,
    reserved_bytes: u64,
    state: State,
    value: Option<T>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct Soname {
    bytes: [u8; naos_sys::loader::MAX_NAME],
    length: u16,
}

impl Soname {
    fn new(name: &[u8]) -> Result<Self, Outcome> {
        if name.len() > naos_sys::loader::MAX_NAME {
            return Err(Outcome::new(Error::LimitExceeded, Stage::Dependencies));
        }
        let mut bytes = [0; naos_sys::loader::MAX_NAME];
        bytes[..name.len()].copy_from_slice(name);
        Ok(Self {
            bytes,
            length: name.len() as u16,
        })
    }

    fn as_slice(&self) -> &[u8] {
        &self.bytes[..usize::from(self.length)]
    }
}

pub struct ModuleTable<T, const N: usize> {
    slots: [Option<Record<T>>; N],
    next_serial: u64,
    next_token: Module,
    adds: u64,
    subs: u64,
}

const INVALID_HANDLE: Outcome = Outcome::new(Error::InvalidHandle, Stage::Lookup);
const REENTRANT: Outcome = Outcome::new(Error::ReentrantOperation, Stage::Init);
const BUSY: Outcome = Outcome::new(Error::Busy, Stage::Dependencies);
const LIMIT: Outcome = Outcome::new(Error::LimitExceeded, Stage::Dependencies);

impl<T, const N: usize> ModuleTable<T, N> {
    /// The token range is process-local. A provider must never be replaced
    /// with another table in the same address space.
    pub const fn new(token_seed: Module) -> Self {
        Self {
            slots: [const { None }; N],
            next_serial: 1,
            next_token: token_seed,
            adds: 0,
            subs: 0,
        }
    }

    /// This transition is called only after checking the requesting source.
    /// Waiters reserve their reference when the load completes.
    pub fn open(&mut self, key: ImageKey, owner: i64) -> Result<Open, Outcome> {
        self.acquire(key, owner, None, Request::Handle)
    }

    pub fn open_with_soname(
        &mut self,
        key: ImageKey,
        owner: i64,
        soname: Option<&[u8]>,
    ) -> Result<Open, Outcome> {
        self.acquire(key, owner, soname, Request::Handle)
    }

    pub fn acquire(
        &mut self,
        key: ImageKey,
        owner: i64,
        soname: Option<&[u8]>,
        request: Request,
    ) -> Result<Open, Outcome> {
        if let Some(slot) = self
            .slots
            .iter()
            .position(|record| record.as_ref().is_some_and(|record| record.key == key))
        {
            let record = self.slots[slot].as_mut().unwrap();
            let instance = Instance {
                slot,
                serial: record.serial,
            };
            return match &mut record.state {
                State::Loading { .. } => self.join_load(instance, owner),
                State::Live {
                    opened,
                    dependents,
                    waiting,
                    ..
                } => {
                    opened
                        .checked_add(*waiting)
                        .and_then(|n| n.checked_add(*dependents))
                        .and_then(|n| n.checked_add(1))
                        .ok_or(LIMIT)?;
                    if request == Request::Dependency {
                        *dependents += 1;
                        return Ok(Open::Ready(Reference::Dependency(instance)));
                    }
                    if *opened == 0 && *waiting == 0 {
                        record.token = take_sequence(&mut self.next_token)?;
                    }
                    *opened += 1;
                    Ok(Open::Ready(Reference::Handle(record.token)))
                }
                State::Failed { error, .. } => Err(*error),
                State::FailedPinned { error, .. } => Err(*error),
                State::Retiring => Ok(Open::Retiring),
                State::ReleasePending => Err(BUSY),
            };
        }
        if soname.is_some()
            && self.slots.iter().flatten().any(|record| {
                record.key.source_domain == key.source_domain
                    && record.key.runtime_set == key.runtime_set
                    && record.soname.as_ref().map(Soname::as_slice) == soname
                    && !matches!(record.state, State::Failed { .. })
            })
        {
            return Err(Outcome::new(Error::IdentityConflict, Stage::Dependencies));
        }
        let slot = self.slots.iter().position(Option::is_none).ok_or(LIMIT)?;
        let serial = take_sequence(&mut self.next_serial)?;
        let token = take_sequence(&mut self.next_token)?;
        let soname = soname.map(Soname::new).transpose()?;
        self.slots[slot] = Some(Record {
            key,
            soname,
            serial,
            token,
            resident: false,
            reserved_bytes: 0,
            state: State::Loading {
                owner,
                blocked_on: None,
                waiters: 0,
                pins: 0,
            },
            value: None,
        });
        Ok(Open::Load(Instance { slot, serial }))
    }

    // Retain the size even while the reservation is leased to a finalizer
    // or release retry outside the module table lock.
    pub fn set_reserved_bytes(&mut self, instance: Instance, bytes: u64) {
        self.record_mut(instance)
            .expect("initializer owns its slot")
            .reserved_bytes = bytes;
    }

    pub fn diagnostics(&self) -> impl Iterator<Item = ModuleInfo> + '_ {
        self.slots.iter().flatten().map(|record| {
            let mut info = ModuleInfo {
                image_id: record.key.image_id,
                generation: record.serial,
                resident: u32::from(record.resident),
                reserved_bytes: record.reserved_bytes,
                ..ModuleInfo::default()
            };
            match record.state {
                State::Loading { waiters, pins, .. } => {
                    info.waiters = waiters;
                    info.pins = pins;
                }
                State::Live {
                    opened,
                    dependents,
                    waiting,
                    pins,
                } => {
                    info.state = ModuleState::Live;
                    info.opens = opened;
                    info.dependents = dependents;
                    info.waiters = waiting;
                    info.pins = pins;
                }
                State::Failed { waiters, error } | State::FailedPinned { waiters, error, .. } => {
                    info.state = ModuleState::Failed;
                    info.waiters = waiters;
                    info.last_failure_stage = error.stage;
                    if let State::FailedPinned { pins, .. } = record.state {
                        info.pins = pins;
                    }
                }
                State::Retiring => info.state = ModuleState::Retiring,
                State::ReleasePending => {
                    info.state = ModuleState::ReleasePending;
                    info.last_failure_stage = Stage::Release as u32;
                }
            }
            info
        })
    }

    // One thread can own a stack of unfinished loads, but can only wait
    // for one other load at a time. Never reserve a waiter that closes a
    // cycle across two or more such stacks.
    fn join_load(&mut self, target: Instance, tid: i64) -> Result<Open, Outcome> {
        let mut cursor = target;
        for _ in 0..N {
            let Some(record) = self.slots[cursor.slot]
                .as_ref()
                .filter(|r| r.serial == cursor.serial)
            else {
                break;
            };
            let State::Loading { owner, .. } = record.state else {
                break;
            };
            if owner == tid {
                return Err(if cursor == target {
                    REENTRANT
                } else {
                    Outcome::new(Error::DependencyCycle, Stage::Dependencies)
                });
            }
            let next = self.slots.iter().flatten().find_map(|r| match r.state {
                State::Loading {
                    owner: loader,
                    blocked_on,
                    ..
                } if loader == owner => blocked_on,
                _ => None,
            });
            let Some(next) = next else { break };
            cursor = next;
        }
        let record = self.record_mut(target).ok_or(INVALID_HANDLE)?;
        let State::Loading { waiters, .. } = &mut record.state else {
            return Err(BUSY);
        };
        // Reserve room for the original caller at publication.
        *waiters = waiters
            .checked_add(1)
            .filter(|&n| n < u32::MAX)
            .ok_or(LIMIT)?;
        self.set_wait_target(tid, Some(target));
        Ok(Open::Wait(target))
    }

    fn set_wait_target(&mut self, tid: i64, target: Option<Instance>) {
        for record in self.slots.iter_mut().flatten() {
            if let State::Loading {
                owner, blocked_on, ..
            } = &mut record.state
            {
                if *owner == tid {
                    *blocked_on = target;
                }
            }
        }
    }

    pub fn publish(&mut self, instance: Instance, value: T, resident: bool) -> Module {
        let Reference::Handle(token) = self.publish_as(instance, value, resident, Request::Handle)
        else {
            unreachable!()
        };
        token
    }

    pub fn publish_as(
        &mut self,
        instance: Instance,
        value: T,
        resident: bool,
        request: Request,
    ) -> Reference {
        let record = self
            .record_mut(instance)
            .expect("initializer owns its slot");
        let State::Loading { waiters, pins, .. } = record.state else {
            unreachable!("only an initializer can publish");
        };
        record.resident = resident;
        record.value = Some(value);
        record.state = State::Live {
            opened: u32::from(request == Request::Handle),
            dependents: u32::from(request == Request::Dependency),
            waiting: waiters,
            pins,
        };
        let token = record.token;
        self.adds = self.adds.saturating_add(1);
        match request {
            Request::Handle => Reference::Handle(token),
            Request::Dependency => Reference::Dependency(instance),
        }
    }

    pub fn fail(&mut self, instance: Instance, error: Outcome, unreleased: Option<T>) {
        let record = self
            .record_mut(instance)
            .expect("initializer owns its slot");
        let State::Loading { waiters, pins, .. } = record.state else {
            unreachable!("only an initializer can fail");
        };
        record.value = unreleased;
        if pins != 0 {
            record.state = State::FailedPinned {
                waiters,
                pins,
                error,
            };
        } else if waiters != 0 {
            record.state = State::Failed { waiters, error };
        } else if record.value.is_some() {
            record.state = State::ReleasePending;
        } else {
            self.slots[instance.slot] = None;
        }
    }

    pub fn claim_waiter(&mut self, instance: Instance, request: Request) -> Wait {
        let record = self
            .record_mut(instance)
            .expect("registered waiter keeps its slot");
        match &mut record.state {
            State::Loading { .. } => Wait::Pending,
            State::Live {
                opened,
                dependents,
                waiting,
                ..
            } if *waiting != 0 => {
                *waiting -= 1;
                if request == Request::Dependency {
                    *dependents += 1;
                    return Wait::Ready(Reference::Dependency(instance));
                }
                *opened += 1;
                Wait::Ready(Reference::Handle(record.token))
            }
            State::Failed { waiters, error } if *waiters != 0 => {
                *waiters -= 1;
                let error = *error;
                if *waiters == 0 {
                    if record.value.is_some() {
                        record.state = State::ReleasePending;
                    } else {
                        self.slots[instance.slot] = None;
                    }
                }
                Wait::Failed(error)
            }
            State::FailedPinned {
                waiters,
                pins,
                error,
            } if *waiters != 0 => {
                *waiters -= 1;
                let error = *error;
                if *waiters == 0 && *pins == 0 {
                    record.state = State::Retiring;
                    self.subs = self.subs.saturating_add(1);
                    Wait::FailedRetiring(error, instance)
                } else {
                    Wait::Failed(error)
                }
            }
            _ => unreachable!("only a waiting open can claim a result"),
        }
    }

    /// Returns the instance to finalize after dropping the lock, if any.
    pub fn cancel_waiter(&mut self, instance: Instance, tid: i64) -> Option<Instance> {
        self.set_wait_target(tid, None);
        let record = self
            .record_mut(instance)
            .expect("registered waiter keeps its slot");
        match &mut record.state {
            State::Loading { waiters, .. } if *waiters != 0 => *waiters -= 1,
            State::Live { waiting, .. } if *waiting != 0 => {
                *waiting -= 1;
                let retired = retire_if_unused(instance, record);
                if retired.is_some() {
                    self.subs = self.subs.saturating_add(1);
                }
                return retired;
            }
            State::Failed { waiters, .. } if *waiters != 0 => {
                *waiters -= 1;
                if *waiters == 0 {
                    if record.value.is_some() {
                        record.state = State::ReleasePending;
                    } else {
                        self.slots[instance.slot] = None;
                    }
                }
            }
            State::FailedPinned { waiters, pins, .. } if *waiters != 0 => {
                *waiters -= 1;
                if *waiters == 0 && *pins == 0 {
                    record.state = State::Retiring;
                    self.subs = self.subs.saturating_add(1);
                    return Some(instance);
                }
            }
            _ => unreachable!("only a waiting open can cancel"),
        }
        None
    }

    /// Lookup and snapshot callers retain the instance until all reads finish.
    pub fn pin_handle(&mut self, token: Module) -> Result<Instance, Outcome> {
        let instance = self.live_handle(token)?;
        self.pin(instance)?;
        Ok(instance)
    }

    pub fn pin(&mut self, instance: Instance) -> Result<(), Outcome> {
        let record = self.record_mut(instance).ok_or(INVALID_HANDLE)?;
        let State::Live { pins, .. } = &mut record.state else {
            return Err(INVALID_HANDLE);
        };
        *pins = pins.checked_add(1).ok_or(LIMIT)?;
        Ok(())
    }

    /// Retain a DSO while its constructors run, before it becomes visible to
    /// ordinary module lookups. Publication carries the pin into `Live`.
    pub fn pin_loading(&mut self, instance: Instance) -> Result<u64, Outcome> {
        let record = self.record_mut(instance).ok_or(INVALID_HANDLE)?;
        let State::Loading { pins, .. } = &mut record.state else {
            return Err(INVALID_HANDLE);
        };
        *pins = pins.checked_add(1).ok_or(LIMIT)?;
        Ok(record.serial)
    }

    pub fn loading_pin_count(&self, instance: Instance) -> u32 {
        self.slots
            .get(instance.slot)
            .and_then(Option::as_ref)
            .filter(|record| record.serial == instance.serial)
            .and_then(|record| match record.state {
                State::Loading { pins, .. } => Some(pins),
                _ => None,
            })
            .unwrap_or(0)
    }

    pub fn value(&self, instance: Instance) -> Option<&T> {
        let record = self.slots.get(instance.slot)?.as_ref()?;
        (record.serial == instance.serial)
            .then_some(record.value.as_ref())
            .flatten()
    }

    pub fn close(&mut self, token: Module) -> Result<Option<Instance>, Outcome> {
        let instance = self.live_handle(token)?;
        let record = self.slots[instance.slot].as_mut().unwrap();
        let State::Live {
            opened, waiting, ..
        } = &mut record.state
        else {
            unreachable!()
        };
        if *opened == 1 && *waiting != 0 {
            // Waiters keep the instance alive but cannot make the old token
            // valid again after the last delivery of that token is closed.
            record.token = take_sequence(&mut self.next_token)?;
        }
        *opened -= 1;
        let retired = retire_if_unused(instance, record);
        if retired.is_some() {
            self.subs = self.subs.saturating_add(1);
        }
        Ok(retired)
    }

    pub fn release_dependency(&mut self, instance: Instance) -> Option<Instance> {
        let record = self
            .record_mut(instance)
            .expect("dependency retains the instance");
        let State::Live { dependents, .. } = &mut record.state else {
            unreachable!()
        };
        *dependents = dependents
            .checked_sub(1)
            .expect("dependency reference required");
        let retired = retire_if_unused(instance, record);
        if retired.is_some() {
            self.subs = self.subs.saturating_add(1);
        }
        retired
    }

    pub fn unpin(&mut self, instance: Instance) -> Option<Instance> {
        let record = self.record_mut(instance).expect("pin keeps its slot");
        let State::Live { pins, .. } = &mut record.state else {
            unreachable!()
        };
        *pins = pins.checked_sub(1).expect("unpin requires a pin");
        let retired = retire_if_unused(instance, record);
        if retired.is_some() {
            self.subs = self.subs.saturating_add(1);
        }
        retired
    }

    /// Pin one live value selected by the caller and return its stable serial
    /// cookie for a later release across a C ABI boundary.
    pub fn pin_matching(&mut self, mut matches: impl FnMut(&T) -> bool) -> Option<u64> {
        for record in self.slots.iter_mut().flatten() {
            let State::Live { pins, .. } = &mut record.state else {
                continue;
            };
            if !record.value.as_ref().is_some_and(&mut matches) {
                continue;
            }
            *pins = pins.checked_add(1)?;
            return Some(record.serial);
        }
        None
    }

    /// Release a pin previously returned by [`Self::pin_matching`].
    pub fn release_cookie(&mut self, cookie: u64) -> CookieRelease {
        let Some((slot, serial)) = self.slots.iter().enumerate().find_map(|(slot, record)| {
            let record = record.as_ref()?;
            (record.serial == cookie).then_some((slot, record.serial))
        }) else {
            return CookieRelease::Invalid;
        };
        let instance = Instance { slot, serial };
        let Some(record) = self.record_mut(instance) else {
            return CookieRelease::Invalid;
        };
        match &mut record.state {
            State::Loading { pins, .. } if *pins != 0 => {
                *pins -= 1;
                CookieRelease::Retained
            }
            State::FailedPinned { waiters, pins, .. } if *pins != 0 => {
                *pins -= 1;
                if *pins == 0 && *waiters == 0 {
                    record.state = State::Retiring;
                    self.subs = self.subs.saturating_add(1);
                    CookieRelease::Retired(instance)
                } else {
                    CookieRelease::Retained
                }
            }
            State::Live { pins, .. } if *pins != 0 => {
                *pins -= 1;
                if retire_if_unused(instance, record).is_some() {
                    self.subs = self.subs.saturating_add(1);
                    CookieRelease::Retired(instance)
                } else {
                    CookieRelease::Retained
                }
            }
            _ => CookieRelease::Invalid,
        }
    }

    /// Transfer the sole finalizer's value to the caller outside the lock.
    pub fn take_retiring(&mut self, instance: Instance) -> Option<T> {
        let record = self.record_mut(instance)?;
        if record.state != State::Retiring {
            return None;
        }
        record.value.take()
    }

    pub fn released(&mut self, instance: Instance, unreleased: Option<T>) {
        let record = self.record_mut(instance).expect("finalizer owns its slot");
        assert!(matches!(
            record.state,
            State::Retiring | State::ReleasePending
        ));
        if let Some(value) = unreleased {
            record.value = Some(value);
            record.state = State::ReleasePending;
        } else {
            self.slots[instance.slot] = None;
        }
    }

    /// Lease one pending release for retry. Its finalizers already completed.
    pub fn retry_release(&mut self, start_slot: usize) -> Option<(Instance, T)> {
        for offset in 0..N {
            let slot = (start_slot % N + offset) % N;
            let Some(record) = &mut self.slots[slot] else {
                continue;
            };
            if record.state == State::ReleasePending {
                if let Some(value) = record.value.take() {
                    return Some((
                        Instance {
                            slot,
                            serial: record.serial,
                        },
                        value,
                    ));
                }
            }
        }
        None
    }

    /// Consume unclosed application references after the last thread has
    /// finished its TLS destructors. Never force a pinned image to retire.
    #[cfg(target_os = "naos")]
    pub fn retire_on_exit(&mut self, instance: Instance) -> Option<Instance> {
        let record = self.record_mut(instance)?;
        if record.resident
            || !matches!(
                record.state,
                State::Live {
                    pins: 0,
                    dependents: 0,
                    waiting: 0,
                    ..
                }
            )
        {
            return None;
        }
        record.state = State::Retiring;
        self.subs = self.subs.saturating_add(1);
        Some(instance)
    }

    pub fn quiescent(&self) -> bool {
        self.slots.iter().flatten().all(|record| {
            matches!(record.state, State::Live { waiting: 0, .. })
        })
    }

    pub fn pin_snapshot(
        &mut self,
        output: &mut [Option<Instance>; N],
    ) -> Result<(usize, u64, u64), Outcome> {
        let mut length = 0;
        for (slot, record) in self.slots.iter().enumerate() {
            let Some(record) = record else { continue };
            if let State::Live { pins, .. } = record.state {
                if pins == u32::MAX {
                    return Err(LIMIT);
                }
                output[length] = Some(Instance {
                    slot,
                    serial: record.serial,
                });
                length += 1;
            }
        }
        output[..length].sort_unstable_by_key(|instance| instance.unwrap().serial);
        for instance in output[..length].iter().flatten() {
            self.pin(*instance).expect("snapshot pins were preflighted");
        }
        Ok((length, self.adds, self.subs))
    }

    fn record_mut(&mut self, instance: Instance) -> Option<&mut Record<T>> {
        self.slots
            .get_mut(instance.slot)?
            .as_mut()
            .filter(|record| record.serial == instance.serial)
    }

    fn live_handle(&self, token: Module) -> Result<Instance, Outcome> {
        self.slots
            .iter()
            .enumerate()
            .find_map(|(slot, record)| {
                let record = record.as_ref()?;
                (record.token == token
                    && matches!(record.state, State::Live { opened, .. } if opened != 0))
                .then_some(Instance {
                    slot,
                    serial: record.serial,
                })
            })
            .ok_or(INVALID_HANDLE)
    }
}

fn take_sequence(sequence: &mut u64) -> Result<u64, Outcome> {
    let value = (*sequence).max(1);
    *sequence = value.checked_add(1).ok_or(LIMIT)?;
    Ok(value)
}

fn retire_if_unused<T>(instance: Instance, record: &mut Record<T>) -> Option<Instance> {
    if !record.resident
        && record.state
            == (State::Live {
                opened: 0,
                dependents: 0,
                waiting: 0,
                pins: 0,
            })
    {
        record.state = State::Retiring;
        Some(instance)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(id: u8) -> ImageKey {
        ImageKey {
            source_domain: 1,
            image_id: [id; naos_sys::loader::IMAGE_ID_SIZE],
            runtime_set: 1,
        }
    }

    #[test]
    fn diagnostics_follow_pins_finalization_and_pending_release_without_taking_a_reference() {
        let mut table = ModuleTable::<u8, 1>::new(1);
        let Open::Load(instance) = table.open(key(3), 1).unwrap() else {
            panic!()
        };
        table.set_reserved_bytes(instance, 8192);
        let token = table.publish(instance, 7, false);
        table.pin(instance).unwrap();
        assert_eq!(table.close(token).unwrap(), None);
        let held = table.diagnostics().next().unwrap();
        assert_eq!(held.generation, instance.serial);
        assert_eq!(
            (held.state, held.opens, held.pins),
            (ModuleState::Live, 0, 1)
        );
        assert_eq!(table.unpin(instance), Some(instance));
        let value = table.take_retiring(instance).unwrap();
        assert_eq!(
            table.diagnostics().next().unwrap().state,
            ModuleState::Retiring
        );
        table.released(instance, Some(value));
        let (retry, _) = table.retry_release(0).unwrap();
        let pending = table.diagnostics().next().unwrap();
        assert_eq!(pending.state, ModuleState::ReleasePending);
        assert_eq!(pending.last_failure_stage, Stage::Release as u32);
        assert_eq!(pending.reserved_bytes, 8192);
        assert_eq!(table.open(key(3), 2), Err(BUSY));
        table.released(retry, None);
        assert_eq!(table.diagnostics().count(), 0);
    }

    #[test]
    fn concurrent_open_reserves_reference_before_first_caller_can_close() {
        let mut table = ModuleTable::<u32, 1>::new(100);
        let Open::Load(instance) = table.open(key(1), 1).unwrap() else {
            panic!()
        };
        assert_eq!(table.open(key(1), 1), Err(REENTRANT));
        assert_eq!(table.open(key(1), 2), Ok(Open::Wait(instance)));
        assert_eq!(table.claim_waiter(instance, Request::Handle), Wait::Pending);
        let token = table.publish(instance, 7, false);
        assert_eq!(table.close(token), Ok(None));
        let Wait::Ready(Reference::Handle(waiter_token)) =
            table.claim_waiter(instance, Request::Handle)
        else {
            panic!()
        };
        assert_ne!(waiter_token, token);
        assert_eq!(table.close(token), Err(INVALID_HANDLE));
        assert_eq!(table.close(waiter_token), Ok(Some(instance)));
        assert_eq!(table.take_retiring(instance), Some(7));
        table.released(instance, Some(7));
        assert_eq!(table.open(key(1), 3), Err(BUSY));
        assert_eq!(table.retry_release(0), Some((instance, 7)));
        assert_eq!(table.retry_release(0), None);
        table.released(instance, None);
        let Open::Load(next_instance) = table.open(key(1), 3).unwrap() else {
            panic!()
        };
        assert_ne!(table.publish(next_instance, 8, false), token);
        assert_eq!(table.pin_handle(token), Err(INVALID_HANDLE));
    }

    #[test]
    fn held_instance_renews_handle_after_final_close() {
        let mut table = ModuleTable::<u32, 1>::new(100);
        let Open::Load(instance) = table.open(key(1), 1).unwrap() else {
            panic!()
        };
        let token = table.publish(instance, 7, false);
        assert_eq!(
            table.open(key(1), 2),
            Ok(Open::Ready(Reference::Handle(token)))
        );
        let pin = table.pin_handle(token).unwrap();
        assert_eq!(table.close(token), Ok(None));
        assert_eq!(table.close(token), Ok(None));
        assert_eq!(table.pin_handle(token), Err(INVALID_HANDLE));
        assert_eq!(table.value(pin), Some(&7));
        let Open::Ready(Reference::Handle(next)) = table.open(key(1), 2).unwrap() else {
            panic!()
        };
        assert_ne!(next, token);
        assert_eq!(table.close(next), Ok(None));
        assert_eq!(table.unpin(pin), Some(instance));
    }

    #[test]
    fn a_cancelled_waiter_does_not_leak_a_reference() {
        let mut table = ModuleTable::<(), 1>::new(0);
        let Open::Load(instance) = table.open(key(1), 1).unwrap() else {
            panic!()
        };
        assert_eq!(table.open(key(1), 2), Ok(Open::Wait(instance)));
        assert_eq!(table.open(key(1), 3), Ok(Open::Wait(instance)));
        assert_eq!(table.cancel_waiter(instance, 2), None);
        let token = table.publish(instance, (), false);
        assert_eq!(table.close(token), Ok(None));
        assert_eq!(table.cancel_waiter(instance, 3), Some(instance));
    }

    #[test]
    fn live_module_pins_do_not_block_fork_quiescence() {
        let mut table = ModuleTable::<(), 1>::new(0);
        let Open::Load(instance) = table.open(key(1), 1).unwrap() else {
            panic!()
        };
        assert!(!table.quiescent());
        table.publish(instance, (), true);
        table.pin(instance).unwrap();
        assert!(table.quiescent());
    }

    #[test]
    fn dependency_references_are_private_even_when_claimed_by_a_waiter() {
        let mut table = ModuleTable::<(), 1>::new(1);
        let Open::Load(instance) = table.acquire(key(1), 1, None, Request::Dependency).unwrap()
        else {
            panic!()
        };
        assert_eq!(
            table.acquire(key(1), 2, None, Request::Dependency),
            Ok(Open::Wait(instance))
        );
        assert_eq!(
            table.publish_as(instance, (), false, Request::Dependency),
            Reference::Dependency(instance)
        );
        assert_eq!(
            table.claim_waiter(instance, Request::Dependency),
            Wait::Ready(Reference::Dependency(instance))
        );
        let Open::Ready(Reference::Handle(handle)) = table.open(key(1), 3).unwrap() else {
            panic!()
        };
        assert_eq!(table.close(handle), Ok(None));
        assert_eq!(table.close(handle), Err(INVALID_HANDLE));
        assert_eq!(table.pin_handle(handle), Err(INVALID_HANDLE));
        assert_eq!(table.release_dependency(instance), None);
        assert_eq!(table.release_dependency(instance), Some(instance));
    }

    #[test]
    fn dependency_wait_cycles_fail_before_waiter_registration() {
        let mut table = ModuleTable::<(), 4>::new(1);
        let Open::Load(a) = table.open(key(1), 11).unwrap() else {
            panic!()
        };
        let Open::Load(b) = table.open(key(2), 22).unwrap() else {
            panic!()
        };
        let Open::Load(c) = table.open(key(3), 33).unwrap() else {
            panic!()
        };
        let Open::Load(nested) = table.open(key(4), 11).unwrap() else {
            panic!()
        };
        assert_eq!(table.open(key(2), 11), Ok(Open::Wait(b)));
        assert_eq!(table.open(key(3), 22), Ok(Open::Wait(c)));
        let cycle = Outcome::new(Error::DependencyCycle, Stage::Dependencies);
        assert_eq!(table.open(key(1), 33), Err(cycle));
        assert_eq!(table.open(key(4), 33), Err(cycle));
        assert_eq!(table.cancel_waiter(c, 22), None);
        assert_eq!(table.open(key(1), 33), Ok(Open::Wait(a)));
        table.fail(b, cycle, None);
        assert_eq!(table.claim_waiter(b, Request::Handle), Wait::Failed(cycle));
        table.fail(nested, cycle, None);
        table.fail(a, cycle, None);
        assert_eq!(table.claim_waiter(a, Request::Handle), Wait::Failed(cycle));
        table.fail(c, cycle, None);
        assert!(table.quiescent());
        for id in 1..=4 {
            assert!(matches!(table.open(key(id), 44), Ok(Open::Load(_))));
        }
    }

    #[test]
    fn all_waiters_observe_the_same_failure() {
        let mut table = ModuleTable::<(), 1>::new(0);
        let Open::Load(instance) = table.open(key(1), 1).unwrap() else {
            panic!()
        };
        assert_eq!(table.open(key(1), 2), Ok(Open::Wait(instance)));
        assert_eq!(table.open(key(1), 3), Ok(Open::Wait(instance)));
        let failure = Outcome::new(Error::InvalidElf, Stage::Parse);
        table.fail(instance, failure, None);
        assert_eq!(
            table.claim_waiter(instance, Request::Handle),
            Wait::Failed(failure)
        );
        assert_eq!(
            table.claim_waiter(instance, Request::Handle),
            Wait::Failed(failure)
        );
        assert!(matches!(table.open(key(1), 1), Ok(Open::Load(_))));
    }

    #[test]
    fn constructor_pin_is_transferred_to_the_published_module() {
        let mut table = ModuleTable::<(), 1>::new(0);
        let Open::Load(instance) = table.open(key(1), 1).unwrap() else {
            panic!()
        };
        let cookie = table.pin_loading(instance).unwrap();
        let token = table.publish(instance, (), false);
        assert_eq!(table.close(token), Ok(None));
        assert_eq!(
            table.release_cookie(cookie),
            CookieRelease::Retired(instance)
        );
        assert_eq!(table.take_retiring(instance), Some(()));
        table.released(instance, None);
    }

    #[test]
    fn constructor_pin_can_be_released_before_publication() {
        let mut table = ModuleTable::<(), 1>::new(0);
        let Open::Load(instance) = table.open(key(1), 1).unwrap() else {
            panic!()
        };
        let cookie = table.pin_loading(instance).unwrap();
        assert_eq!(table.release_cookie(cookie), CookieRelease::Retained);
        let token = table.publish(instance, (), false);
        assert_eq!(table.close(token), Ok(Some(instance)));
    }

    #[test]
    fn failed_initialization_keeps_code_alive_until_registered_dtors_release() {
        let mut table = ModuleTable::<u32, 1>::new(0);
        let Open::Load(instance) = table.open(key(1), 1).unwrap() else {
            panic!()
        };
        assert_eq!(table.open(key(1), 2), Ok(Open::Wait(instance)));
        let cookie = table.pin_loading(instance).unwrap();
        let failure = Outcome::new(Error::AccessDenied, Stage::Source);
        table.fail(instance, failure, Some(42));
        assert_eq!(
            table.claim_waiter(instance, Request::Handle),
            Wait::Failed(failure)
        );
        assert_eq!(
            table.release_cookie(cookie),
            CookieRelease::Retired(instance)
        );
        assert_eq!(table.take_retiring(instance), Some(42));
        table.released(instance, None);
    }

    #[test]
    fn a_snapshot_retains_published_instances_and_excludes_later_opens() {
        let mut table = ModuleTable::<u32, 3>::new(100);
        let Open::Load(first) = table.open(key(1), 1).unwrap() else {
            panic!()
        };
        let first_token = table.publish(first, 10, true);
        let Open::Load(second) = table.open(key(2), 2).unwrap() else {
            panic!()
        };
        let second_token = table.publish(second, 20, false);
        let mut snapshot = [None; 3];
        assert_eq!(table.pin_snapshot(&mut snapshot), Ok((2, 2, 0)));
        assert_eq!(table.close(first_token), Ok(None));
        assert_eq!(table.close(second_token), Ok(None));
        let Open::Load(third) = table.open(key(3), 3).unwrap() else {
            panic!()
        };
        table.publish(third, 30, false);
        assert_eq!(snapshot, [Some(first), Some(second), None]);
        assert_eq!(table.value(second), Some(&20));
        assert_eq!(table.unpin(first), None);
        assert_eq!(table.unpin(second), Some(second));
        assert_eq!(table.open(key(2), 3), Ok(Open::Retiring));
    }

    #[test]
    fn different_identities_may_not_claim_the_same_soname_in_one_scope() {
        let mut table = ModuleTable::<(), 3>::new(100);
        let name = b"libsame.so".to_vec();
        let Open::Load(instance) = table.open_with_soname(key(1), 1, Some(&name)).unwrap() else {
            panic!()
        };
        let token = table.publish(instance, (), false);
        assert_eq!(
            table.open_with_soname(key(2), 2, Some(&name)),
            Err(Outcome::new(Error::IdentityConflict, Stage::Dependencies)),
        );
        assert!(matches!(
            table.open_with_soname(
                ImageKey {
                    source_domain: 2,
                    ..key(2)
                },
                2,
                Some(&name)
            ),
            Ok(Open::Load(_))
        ));
        assert_eq!(table.close(token), Ok(Some(instance)));
        assert_eq!(table.take_retiring(instance), Some(()));
        table.released(instance, None);
        assert!(matches!(
            table.open_with_soname(key(2), 2, Some(&name)),
            Ok(Open::Load(_))
        ));
    }

    #[test]
    fn ordinary_closes_cannot_consume_a_resident_reference() {
        let mut table = ModuleTable::<u32, 1>::new(100);
        let Open::Load(instance) = table.open(key(1), 1).unwrap() else {
            panic!()
        };
        let token = table.publish(instance, 5, true);
        assert_eq!(table.close(token), Ok(None));
        assert_eq!(table.close(token), Err(INVALID_HANDLE));
        assert_eq!(table.value(instance), Some(&5));
        assert_eq!(
            table.open(key(1), 2),
            Ok(Open::Ready(Reference::Handle(token + 1)))
        );
    }
}
