use crate::Size;
use std::{
    io::{self, Read, Write},
    net::{TcpStream, ToSocketAddrs},
    sync::{Arc, Mutex},
    time::Duration,
};

const IAC: u8 = 255;
const WILL: u8 = 251;
const WONT: u8 = 252;
const DO: u8 = 253;
const DONT: u8 = 254;
const SB: u8 = 250;
const SE: u8 = 240;
const BINARY: u8 = 0;
const ECHO: u8 = 1;
const SGA: u8 = 3;
const TTYPE: u8 = 24;
const NAWS: u8 = 31;

type Control = Arc<Mutex<Output>>;

pub(crate) fn connect(host: &str, port: u16, size: Size) -> io::Result<(Reader, Writer)> {
    let mut last_error = io::Error::new(io::ErrorKind::NotFound, "No Telnet address resolved");
    for address in (host, port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&address, Duration::from_secs(4)) {
            Ok(socket) => {
                socket.set_read_timeout(Some(Duration::from_millis(100)))?;
                socket.set_write_timeout(Some(Duration::from_secs(1)))?;
                socket.set_nodelay(true)?;
                let output = Arc::new(Mutex::new(Output {
                    socket: socket.try_clone()?,
                    local: [false; 256],
                    remote: [false; 256],
                    size,
                }));
                return Ok((
                    Reader {
                        socket,
                        output: output.clone(),
                        decoder: Decoder::default(),
                        after_cr: false,
                    },
                    Writer { output },
                ));
            }
            Err(error) => last_error = error,
        }
    }
    Err(last_error)
}

struct Output {
    socket: TcpStream,
    local: [bool; 256],
    remote: [bool; 256],
    size: Size,
}

impl Output {
    fn negotiate(&mut self, command: u8, option: u8) -> io::Result<()> {
        let index = usize::from(option);
        let mut announce_size = false;
        let reply = match command {
            WILL if matches!(option, BINARY | ECHO | SGA) => {
                if std::mem::replace(&mut self.remote[index], true) {
                    return Ok(());
                }
                DO
            }
            WILL => DONT,
            WONT if std::mem::take(&mut self.remote[index]) => DONT,
            DO if matches!(option, BINARY | SGA | TTYPE | NAWS) => {
                if std::mem::replace(&mut self.local[index], true) {
                    return Ok(());
                }
                announce_size = option == NAWS;
                WILL
            }
            DO => WONT,
            DONT if std::mem::take(&mut self.local[index]) => WONT,
            _ => return Ok(()),
        };
        self.socket.write_all(&[IAC, reply, option])?;
        if announce_size {
            self.send_size()?
        }
        Ok(())
    }

    fn send_size(&mut self) -> io::Result<()> {
        if self.local[usize::from(NAWS)] {
            let mut frame = vec![IAC, SB, NAWS];
            for value in self
                .size
                .columns
                .to_be_bytes()
                .into_iter()
                .chain(self.size.rows.to_be_bytes())
            {
                append_data(&mut frame, value);
            }
            frame.extend([IAC, SE]);
            self.socket.write_all(&frame)?;
        }
        Ok(())
    }
}

pub(crate) struct Writer {
    output: Control,
}

impl Writer {
    pub(crate) fn resize_handle(&self) -> impl Fn(Size) -> io::Result<()> + Send + Sync + 'static {
        let output = self.output.clone();
        move |size| {
            let mut output = output.lock().unwrap();
            output.size = size;
            output.send_size()
        }
    }
}

impl Write for Writer {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let mut output = self.output.lock().unwrap();
        let binary = output.local[usize::from(BINARY)];
        let mut escaped = Vec::with_capacity(buffer.len());
        for (index, &byte) in buffer.iter().enumerate() {
            append_data(&mut escaped, byte);
            if !binary && byte == b'\r' && buffer.get(index + 1) != Some(&b'\n') {
                escaped.push(b'\n');
            }
        }
        output.socket.write_all(&escaped)?;
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.output.lock().unwrap().socket.flush()
    }
}

fn append_data(output: &mut Vec<u8>, byte: u8) {
    output.push(byte);
    if byte == IAC {
        output.push(IAC)
    }
}

#[derive(Default)]
enum State {
    #[default]
    Data,
    Command,
    Option(u8),
    Sub {
        prefix: [u8; 2],
        count: usize,
        escaped: bool,
    },
}

enum Event {
    Data(u8),
    Option(u8, u8),
    RequestTerminalType,
}

#[derive(Default)]
struct Decoder {
    state: State,
}

impl Decoder {
    fn push(&mut self, value: u8) -> Option<Event> {
        match std::mem::take(&mut self.state) {
            State::Data if value == IAC => self.state = State::Command,
            State::Data => return Some(Event::Data(value)),
            State::Command => match value {
                IAC => return Some(Event::Data(IAC)),
                WILL | WONT | DO | DONT => self.state = State::Option(value),
                SB => {
                    self.state = State::Sub {
                        prefix: [0; 2],
                        count: 0,
                        escaped: false,
                    }
                }
                _ => {}
            },
            State::Option(command) => return Some(Event::Option(command, value)),
            State::Sub {
                mut prefix,
                mut count,
                escaped,
            } => {
                if escaped && value == SE {
                    return (count == 2 && prefix == [TTYPE, 1])
                        .then_some(Event::RequestTerminalType);
                }
                if escaped || value != IAC {
                    if let Some(slot) = prefix.get_mut(count) {
                        *slot = value;
                    }
                    count = (count + 1).min(3);
                }
                self.state = State::Sub {
                    prefix,
                    count,
                    escaped: !escaped && value == IAC,
                };
            }
        }
        None
    }
}

pub(crate) struct Reader {
    socket: TcpStream,
    output: Control,
    decoder: Decoder,
    after_cr: bool,
}

impl Read for Reader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let mut wire = [0; 8192];
        let limit = buffer.len().min(wire.len());
        let received = self.socket.read(&mut wire[..limit])?;
        if received == 0 {
            return Ok(0);
        }
        let mut count = 0;
        let mut binary = self.output.lock().unwrap().remote[usize::from(BINARY)];
        for &byte in &wire[..received] {
            match self.decoder.push(byte) {
                Some(Event::Data(value)) => {
                    if binary || !self.after_cr || value != 0 {
                        buffer[count] = value;
                        count += 1;
                    }
                    self.after_cr = value == b'\r';
                }
                Some(Event::Option(command, option)) => {
                    let mut output = self.output.lock().unwrap();
                    output.negotiate(command, option)?;
                    binary = output.remote[usize::from(BINARY)];
                }
                Some(Event::RequestTerminalType) => {
                    let mut output = self.output.lock().unwrap();
                    if output.local[usize::from(TTYPE)] {
                        output
                            .socket
                            .write_all(b"\xff\xfa\x18\x00XTERM-256COLOR\xff\xf0")?;
                    }
                }
                None => {}
            }
        }
        if count > 0 {
            Ok(count)
        } else {
            Err(io::ErrorKind::WouldBlock.into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Session;
    use std::{net::TcpListener, thread, time::Instant};

    #[test]
    fn telnet_session_negotiates_and_renders_a_loopback_echo() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (ready, negotiated) = std::sync::mpsc::channel();
        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            socket.write_all(&[IAC, WILL, ECHO, IAC, DO, NAWS]).unwrap();
            let mut negotiation = [0; 15];
            socket.read_exact(&mut negotiation).unwrap();
            assert_eq!(
                &negotiation[..],
                &[
                    IAC, DO, ECHO, IAC, WILL, NAWS, IAC, SB, NAWS, 0, 80, 0, 24, IAC, SE
                ]
            );
            ready.send(()).unwrap();
            let mut input = [0; 6];
            socket.read_exact(&mut input).unwrap();
            assert_eq!(&input, b"test\r\n");
            socket.write_all(b"telnet echo\r\n").unwrap();
        });
        let session =
            Session::open_telnet("127.0.0.1", port, Size::checked(80, 24).unwrap(), 200).unwrap();
        negotiated.recv_timeout(Duration::from_secs(4)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(4);
        let mut cells = Vec::new();
        assert!(session.input("test\r".into()).unwrap());
        loop {
            if let Some(view) = session.try_snapshot(None, &mut cells).unwrap() {
                if cells.chunks_exact(view.columns).any(|row| {
                    row.iter()
                        .map(|cell| cell.character)
                        .take(11)
                        .eq("telnet echo".chars())
                }) {
                    break;
                }
            }
            assert!(
                Instant::now() < deadline,
                "Telnet echo did not reach the VT grid"
            );
            thread::sleep(Duration::from_millis(10));
        }
        server.join().unwrap();
    }
}
