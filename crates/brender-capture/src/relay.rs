use std::io::{self, ErrorKind};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::time::Instant;

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::{Errno, read, retry_on_intr, write};
use rustix::pipe::PIPE_BUF;

use crate::{DRAIN_TIMEOUT, RingTail};

const READABLE: PollFlags = PollFlags::IN.union(PollFlags::HUP).union(PollFlags::ERR);

pub fn relay_streams(
    input: impl AsFd,
    output: impl AsFd,
    control: UnixStream,
    mut tail: RingTail,
) -> io::Result<()> {
    let mut buffer = vec![0; 64 * 1024];
    let mut eof = false;
    loop {
        let mut fds = [
            PollFd::new(&control, READABLE),
            PollFd::new(&input, READABLE),
        ];
        let (watched, _) = fds.split_at_mut(if eof { 1 } else { 2 });
        retry_on_intr(|| poll(watched, None))?;
        let [link, _] = fds;
        if !link.revents().is_empty() {
            break;
        }
        let chunk = forward(&input, &output, Some(&control), &mut buffer)?;
        eof = chunk.is_empty();
        tail.push(chunk);
    }

    let deadline = Instant::now() + DRAIN_TIMEOUT;
    while !eof && Instant::now() < deadline && ready(&input, READABLE)? {
        let chunk = forward(&input, &output, None, &mut buffer)?;
        eof = chunk.is_empty();
        tail.push(chunk);
    }
    let report = tail.write_report(&control);
    drop(control);
    while !eof {
        eof = forward(&input, &output, None, &mut buffer)?.is_empty();
    }
    match report {
        Err(e) if matches!(e.kind(), ErrorKind::BrokenPipe | ErrorKind::ConnectionReset) => Ok(()),
        result => result,
    }
}

fn ready(fd: &impl AsFd, events: PollFlags) -> io::Result<bool> {
    let mut fds = [PollFd::new(fd, events)];
    retry_on_intr(|| poll(&mut fds, Some(&Timespec::default())))?;
    let [fd] = fds;
    Ok(fd.revents().intersects(events))
}

fn writable(output: &impl AsFd, control: Option<&UnixStream>) -> io::Result<bool> {
    let Some(link) = control else {
        return ready(output, PollFlags::OUT);
    };
    let mut fds = [
        PollFd::new(link, READABLE),
        PollFd::new(output, PollFlags::OUT),
    ];
    retry_on_intr(|| poll(&mut fds, None))?;
    let [_, sink] = fds;
    Ok(sink.revents().contains(PollFlags::OUT))
}

fn forward<'a>(
    input: &impl AsFd,
    output: &impl AsFd,
    control: Option<&UnixStream>,
    buffer: &'a mut [u8],
) -> io::Result<&'a [u8]> {
    let count = retry_on_intr(|| read(input, &mut *buffer))?;
    let (chunk, _) = buffer.split_at(count);
    let mut rest = chunk;
    while !rest.is_empty() && writable(output, control)? {
        let (part, _) = rest.split_at(rest.len().min(PIPE_BUF));
        match retry_on_intr(|| write(output, part)) {
            Ok(written @ 1..) => rest = rest.split_at(written).1,
            Err(Errno::AGAIN) if control.is_some() => {}
            _ => break,
        }
    }
    Ok(chunk)
}
