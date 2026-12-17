//! Payload-only Channel adapter. No capabilities, paths or shared writable
//! buffers cross the results channel.
use super::{MAX_FRAME, Message, SendError};
use naos_idl::ChannelEndpoint;
use naos_sys as sys;

pub fn send(endpoint: &ChannelEndpoint, msg: &Message) -> Result<(), SendError> {
    let bytes = msg.encode().ok_or(SendError::InvalidBatch)?;
    let frame = sys::ChannelSendFrame {
        struct_size: size_of::<sys::ChannelSendFrame>() as u32,
        bytes: bytes.as_ptr() as u64,
        byte_count: bytes.len() as u64,
        ..Default::default()
    };
    // SAFETY: synchronous call with a live frame and immutable byte buffer.
    match unsafe { sys::_na_channel_send(endpoint.get(), &frame) } {
        sys::STATUS_OK => Ok(()),
        sys::STATUS_WOULD_BLOCK => Err(SendError::Full),
        sys::STATUS_PEER_CLOSED => Err(SendError::Closed),
        status => Err(SendError::Transport(status)),
    }
}

pub fn receive(endpoint: &ChannelEndpoint) -> Result<Message, sys::Status> {
    let mut bytes = [0u8; MAX_FRAME];
    let mut frame = sys::ChannelReceiveFrame {
        struct_size: size_of::<sys::ChannelReceiveFrame>() as u32,
        bytes: bytes.as_mut_ptr() as u64,
        byte_capacity: bytes.len() as u64,
        ..Default::default()
    };
    // SAFETY: no resource slots, bounded output on the caller's stack.
    let status = unsafe { sys::_na_channel_receive(endpoint.get(), &mut frame) };
    if status != sys::STATUS_OK {
        return Err(status);
    }
    if frame.responder != sys::HANDLE_INVALID {
        unsafe {
            sys::_na_handle_close(frame.responder);
        }
        return Err(sys::STATUS_INVALID_MESSAGE);
    }
    bytes
        .get(..frame.actual_bytes as usize)
        .and_then(Message::decode)
        .ok_or(sys::STATUS_INVALID_MESSAGE)
}
