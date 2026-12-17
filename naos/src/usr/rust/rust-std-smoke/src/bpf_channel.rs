//! Exercise the real NaOS result transport with known filter outcomes. The
//! Linux agent fixture separately validates native rbpf JIT execution.
use naos_bpf_agent::{Event, MAX_FRAME, Message, Output, SendError, Stage, Stats, channel};
use naos_idl::ChannelEndpoint;
use naos_sys as sys;

fn check() -> Result<(), ()> {
    let options = sys::ChannelOptions {
        struct_size: size_of::<sys::ChannelOptions>() as u32,
        max_messages: 1,
        max_bytes: MAX_FRAME as u64,
        max_resources: 1,
        ..Default::default()
    };
    let (agent, cli) = ChannelEndpoint::create(Some(&options)).map_err(|_| ())?;
    let send = |message: &Message| channel::send(&agent, message);
    let ready = Message::Ready { instructions: 8 };
    send(&ready).map_err(|_| ())?;
    if channel::receive(&cli) != Ok(ready) {
        return Err(());
    }
    let event = Event {
        cpu: 2,
        tid: 42,
        sequence: 11,
        ..Default::default()
    };
    let mut output = Output::default();
    output
        .submit(&[(event, 53), (event, 0)], 1, send)
        .map_err(|_| ())?;
    output
        .submit(&[(event, 54), (event, 55)], 2, send)
        .map_err(|_| ())?;
    channel::send(&cli, &Message::Stop).map_err(|_| ())?;
    if channel::receive(&agent) != Ok(Message::Stop) {
        return Err(());
    }
    let done = output.finish();
    if send(&done) != Err(SendError::Full) {
        return Err(());
    }
    let Ok(Message::Results {
        sequence: 1,
        kept,
        stats,
    }) = channel::receive(&cli)
    else {
        return Err(());
    };
    if kept != [(event, 53)] || stats.filtered != 1 || stats.delivered != 1 {
        return Err(());
    }
    send(&done).map_err(|_| ())?;
    if channel::receive(&cli)
        != Ok(Message::Done(Stats {
            kernel_dropped: 2,
            filtered: 1,
            output_dropped: 2,
            delivered: 1,
        }))
    {
        return Err(());
    }
    let error = Message::Error {
        stage: Stage::Publish,
        reason: "test denied".into(),
    };
    send(&error).map_err(|_| ())?;
    if channel::receive(&cli) != Ok(error) {
        return Err(());
    }
    drop(cli);
    if send(&done) != Err(SendError::Closed) {
        return Err(());
    }
    Ok(())
}

pub fn run() -> std::process::ExitCode {
    if check().is_ok() {
        crate::native_smoke::log(
            b"rust-smoke-suite: bpf channel results, backpressure and stop passed\0",
        );
        std::process::ExitCode::SUCCESS
    } else {
        crate::native_smoke::log(b"rust-smoke-suite: bpf channel failed\0");
        std::process::ExitCode::FAILURE
    }
}
