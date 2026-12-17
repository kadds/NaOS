use super::{Event, MAX_BATCH, Message, Output, SendError, Stage};
use rbpf::{EbpfVmRaw, Error, error::JitError};
use std::ffi::{CStr, c_char};

unsafe extern "C" {
    fn naos_bpf_program(
        data: *const u8,
        size: usize,
        section: *const c_char,
        offset: *mut usize,
        count: *mut usize,
        pc: *mut usize,
    ) -> *const c_char;
}

fn failure(stage: Stage, reason: impl ToString) -> Message {
    let mut reason = reason.to_string();
    reason.truncate(reason.floor_char_boundary(256));
    Message::Error { stage, reason }
}

struct Agent<'a> {
    vm: EbpfVmRaw<'a>,
    instructions: u32,
    output: Output,
}

#[derive(Debug)]
enum Fault {
    Report(Message),
    Channel(SendError),
}

impl<'a> Agent<'a> {
    /// The owner must authorize the immutable object before handing it to the
    /// agent. The VM borrows exactly the verified section for its full lifetime.
    pub fn compile(object: &'a [u8], section: &CStr) -> Result<Self, Message> {
        let (mut offset, mut count, mut pc) = (0, 0, usize::MAX);
        // SAFETY: the verifier only reads these slices and writes three sizes.
        let error = unsafe {
            naos_bpf_program(
                object.as_ptr(),
                object.len(),
                section.as_ptr(),
                &mut offset,
                &mut count,
                &mut pc,
            )
        };
        if !error.is_null() {
            // SAFETY: diagnostics from the C ABI have static storage.
            let reason = unsafe { CStr::from_ptr(error) }.to_string_lossy();
            return Err(if pc == usize::MAX {
                failure(Stage::Object, reason)
            } else {
                failure(Stage::Verify, format!("instruction {pc}: {reason}"))
            });
        }
        let code = object
            .get(offset..)
            .and_then(|data| data.get(..count.checked_mul(8)?))
            .ok_or_else(|| failure(Stage::Object, "invalid program range"))?;
        let mut vm = EbpfVmRaw::new(Some(code)).map_err(|error| failure(Stage::Verify, error))?;
        vm.jit_compile().map_err(|error| {
            let stage = match error {
                Error::Jit(JitError::MemoryProtection(_)) => Stage::Publish,
                _ => Stage::Compile,
            };
            failure(stage, error)
        })?;
        Ok(Self {
            vm,
            instructions: count as u32,
            output: Output::default(),
        })
    }

    pub fn ready(&self) -> Message {
        Message::Ready {
            instructions: self.instructions,
        }
    }

    pub fn process(
        &mut self,
        events: &[Event],
        kernel_dropped: u64,
        send: impl FnOnce(&Message) -> Result<(), SendError>,
    ) -> Result<(), Fault> {
        if events.len() > MAX_BATCH || kernel_dropped < self.output.stats().kernel_dropped {
            return Err(Fault::Channel(SendError::InvalidBatch));
        }
        let mut rows = [(Event::default(), 0); MAX_BATCH];
        for (row, &event) in rows.iter_mut().zip(events) {
            let mut copy = event.bytes();
            // SAFETY: both verifiers accepted the immutable code. Our subset
            // limits loads to the 64-byte copy and initialized private stack,
            // forbids pointer arithmetic, and permits only forward branches.
            let value = unsafe { self.vm.execute_program_jit(&mut copy) }
                .map_err(|e| Fault::Report(failure(Stage::Execute, e)))?;
            *row = (event, value);
        }
        self.output
            .submit(&rows[..events.len()], kernel_dropped, send)
            .map_err(Fault::Channel)
    }

    pub fn finish(self) -> Message {
        self.output.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::process::{Command, Stdio};

    fn object(source: &[u8]) -> Vec<u8> {
        let mut clang = Command::new("clang")
            .args([
                "--target=bpfel",
                "-I",
                "../../bin",
                "-O2",
                "-x",
                "c",
                "-c",
                "-",
                "-o",
                "-",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        clang.stdin.take().unwrap().write_all(source).unwrap();
        let output = clang.wait_with_output().unwrap();
        assert!(output.status.success());
        output.stdout
    }

    #[test]
    fn jit_matches_interpreter_for_several_input_values() {
        let elf = object(include_bytes!(
            "../../../../../../doc/examples/filter.bpf.c"
        ));
        let mut agent = Agent::compile(&elf, c".text").unwrap();
        assert!(matches!(agent.ready(), Message::Ready { .. }));
        for cpu in 0..4 {
            for tid in [0, 1, 42, 1u64 << 34] {
                let event = Event {
                    cpu,
                    tid,
                    sequence: 3,
                    ..Default::default()
                };
                let expected = agent.vm.execute_program(&mut event.bytes()).unwrap();
                let mut actual = 0;
                agent
                    .process(&[event], 0, |msg| {
                        let Message::Results { kept, .. } = msg else {
                            panic!()
                        };
                        actual = kept[0].1;
                        Ok(())
                    })
                    .unwrap();
                assert_eq!(actual, expected);
                assert_eq!(actual, if cpu == 2 { tid + 3 } else { 0 });
            }
        }
    }

    #[test]
    fn bad_objects_and_forbidden_writes_produce_error_frames() {
        let elf = object(b"int filter(unsigned *event) { *event = 7; return 1; }");
        for (section, stage) in [(c".text", Stage::Verify), (c"missing", Stage::Object)] {
            let err = Agent::compile(&elf, section).err().unwrap();
            assert!(matches!(err, Message::Error { stage: actual, .. } if stage == actual));
            assert_eq!(Message::decode(&err.encode().unwrap()), Some(err));
        }
    }
}

/// One active agent thread owns this state. Keep at most one control frame
/// pending and resume it on writability. The reader must not be polled before
/// READY is committed or after STOP/ERROR.
pub struct Session<'a> {
    agent: Option<Agent<'a>>,
    pending: Option<Message>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Progress {
    WaitWritable,
    ReadEvents,
    Finished,
}

impl<'a> Session<'a> {
    pub fn prepare(object: &'a [u8], section: &CStr) -> Self {
        match Agent::compile(object, section) {
            Ok(agent) => Self {
                pending: Some(agent.ready()),
                agent: Some(agent),
            },
            Err(error) => Self {
                pending: Some(error),
                agent: None,
            },
        }
    }

    pub fn flush(
        &mut self,
        send: impl FnOnce(&Message) -> Result<(), SendError>,
    ) -> Result<Progress, SendError> {
        if let Some(control) = self.pending.as_ref() {
            match send(control) {
                Err(SendError::Full) => return Ok(Progress::WaitWritable),
                Err(error) => {
                    self.revoke();
                    return Err(error);
                }
                Ok(()) => self.pending = None,
            }
        }
        Ok(if self.agent.is_some() {
            Progress::ReadEvents
        } else {
            Progress::Finished
        })
    }

    pub fn events(
        &mut self,
        events: &[Event],
        dropped: u64,
        send: impl FnOnce(&Message) -> Result<(), SendError>,
    ) -> Result<(), SendError> {
        if self.pending.is_some() {
            return Err(SendError::InvalidBatch);
        }
        let agent = self.agent.as_mut().ok_or(SendError::InvalidBatch)?;
        match agent.process(events, dropped, send) {
            Ok(()) => Ok(()),
            Err(Fault::Channel(error)) => {
                self.revoke();
                Err(error)
            }
            Err(Fault::Report(error)) => {
                self.revoke();
                self.pending = Some(error);
                Ok(())
            }
        }
    }

    pub fn control(&mut self, bytes: &[u8]) -> Result<(), SendError> {
        if Message::decode(bytes) != Some(Message::Stop) {
            self.revoke();
            return Err(SendError::InvalidBatch);
        }
        self.stop();
        Ok(())
    }

    pub(crate) fn stop(&mut self) {
        if let Some(agent) = self.agent.take() {
            self.pending = Some(agent.finish());
        }
    }

    pub fn revoke(&mut self) {
        self.pending = None;
        self.agent = None;
    }
}
