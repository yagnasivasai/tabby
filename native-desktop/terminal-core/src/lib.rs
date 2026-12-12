use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex, TryLockError, Weak};
use std::thread;
use std::time::{Duration, Instant};

use alacritty_terminal::Term;
use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::{Config, color::Colors};
use alacritty_terminal::vte::ansi::{Color, NamedColor, Processor, StdSyncHandler};
use anyhow::{Result, anyhow};
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};

mod shell_directory;
#[cfg(feature = "ssh")]
pub mod ssh;
mod telnet;

pub use alacritty_terminal::term::TermMode;
pub use alacritty_terminal::term::cell::Flags as CellFlags;
pub use alacritty_terminal::vte::ansi::CursorShape;

pub const MAX_INPUT_BYTES: usize = 64 * 1024;
#[derive(Clone)]
struct Events(Weak<SyncSender<String>>);

impl EventListener for Events {
    fn send_event(&self, event: Event) {
        if let Event::PtyWrite(text) = event
            && let Some(writer) = self.0.upgrade()
        {
            let _ = writer.try_send(text);
        }
    }
}

#[derive(Clone, Copy)]
pub struct Size {
    pub rows: u16,
    pub columns: u16,
}

impl Size {
    pub fn checked(columns: u16, rows: u16) -> Result<Self> {
        if !(2..=500).contains(&columns) || !(1..=300).contains(&rows) {
            return Err(anyhow!("Invalid terminal dimensions"));
        }
        Ok(Self { rows, columns })
    }

    fn pty(self) -> PtySize {
        PtySize {
            rows: self.rows,
            cols: self.columns,
            pixel_width: 0,
            pixel_height: 0,
        }
    }
}

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        usize::from(self.rows)
    }

    fn screen_lines(&self) -> usize {
        usize::from(self.rows)
    }

    fn columns(&self) -> usize {
        usize::from(self.columns)
    }
}

struct State {
    term: Term<Events>,
    palette: Palette,
    revision: u64,
    ended: bool,
    shell_directory: Option<String>,
    bytes_read: u64,
    reads: u64,
    parse_time: Duration,
    read_time: Duration,
    lock_wait: Duration,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Palette {
    pub foreground: Option<u32>,
    pub background: Option<u32>,
    pub cursor: Option<u32>,
    pub ansi: [Option<u32>; 16],
}

pub struct TerminalDiagnostics {
    pub pty_bytes_read: f64,
    pub pty_reads: f64,
    pub vt_parse_milliseconds: f64,
    pub pty_read_milliseconds: f64,
    pub grid_lock_wait_milliseconds: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayCell {
    pub character: char,
    pub foreground: u32,
    pub background: u32,
    pub flags: CellFlags,
    pub combining: [char; 4],
}

impl DisplayCell {
    pub fn is_spacer(self) -> bool {
        self.flags
            .intersects(CellFlags::WIDE_CHAR_SPACER | CellFlags::LEADING_WIDE_CHAR_SPACER)
    }

    pub fn append_text(self, output: &mut String) {
        if !self.is_spacer() {
            output.push(self.character);
            output.extend(self.combining.into_iter().take_while(|mark| *mark != '\0'));
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Viewport {
    pub revision: u64,
    pub columns: usize,
    pub rows: usize,
    pub cursor: Option<(usize, usize, CursorShape)>,
    pub display_offset: usize,
    pub history_size: usize,
    pub ended: bool,
    pub mode: TermMode,
    pub background: u32,
    pub cursor_color: u32,
}

type Master = Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>;
type RemoteResize = Box<dyn Fn(Size) -> std::io::Result<()> + Send + Sync>;

struct TransportIo {
    reader: Box<dyn Read + Send>,
    writer: Box<dyn Write + Send>,
    master: Option<Box<dyn MasterPty + Send>>,
    killer: Option<Box<dyn ChildKiller + Send + Sync>>,
    remote_resize: Option<RemoteResize>,
    shutdown: Option<Box<dyn FnOnce() + Send + Sync>>,
}

pub struct Session {
    state: Arc<Mutex<State>>,
    input: Option<Arc<SyncSender<String>>>,
    master: Master,
    killer: Option<Box<dyn ChildKiller + Send + Sync>>,
    closing: Arc<AtomicBool>,
    remote_resize: Option<RemoteResize>,
    shutdown: Option<Box<dyn FnOnce() + Send + Sync>>,
    updates: async_channel::Sender<()>,
    notifications: async_channel::Receiver<()>,
}

fn native_error(error: impl std::fmt::Display) -> anyhow::Error {
    anyhow!(error.to_string())
}
impl Session {
    pub fn open(
        executable: String,
        args: Vec<String>,
        cwd: String,
        size: Size,
        history: u32,
        environment: Option<HashMap<String, String>>,
    ) -> Result<Self> {
        let pair = native_pty_system()
            .openpty(size.pty())
            .map_err(native_error)?;
        let mut command = CommandBuilder::new(executable);
        command.args(args);
        command.cwd(cwd);
        command.env("TERM", "xterm-256color");
        command.env("COLORTERM", "truecolor");
        if let Some(environment) = environment {
            command.env_clear();
            for (key, value) in environment {
                command.env(key, value);
            }
        }
        let reader = pair.master.try_clone_reader().map_err(native_error)?;
        let writer = pair.master.take_writer().map_err(native_error)?;
        let mut child = pair.slave.spawn_command(command).map_err(native_error)?;
        drop(pair.slave);
        let killer = child.clone_killer();
        let terminal = Self::start(
            size,
            history,
            TransportIo {
                reader,
                writer,
                master: Some(pair.master),
                killer: Some(killer),
                remote_resize: None,
                shutdown: None,
            },
        )?;
        let master = Arc::clone(&terminal.master);
        thread::Builder::new()
            .name("relay-pty-wait".into())
            .spawn(move || {
                let _ = child.wait();
                let closed = master.lock().unwrap().take();
                drop(closed);
            })
            .map_err(native_error)?;
        Ok(terminal)
    }

    pub fn open_serial(port: &str, baud_rate: u32, size: Size, history: u32) -> Result<Self> {
        let mut reader = serial2::SerialPort::open(port, baud_rate)?;
        reader.set_read_timeout(Duration::from_millis(100))?;
        reader.set_write_timeout(Duration::from_secs(1))?;
        let writer = reader.try_clone()?;
        Self::start(
            size,
            history,
            TransportIo {
                reader: Box::new(reader),
                writer: Box::new(writer),
                master: None,
                killer: None,
                remote_resize: None,
                shutdown: None,
            },
        )
    }

    pub fn open_telnet(host: &str, port: u16, size: Size, history: u32) -> Result<Self> {
        let (reader, writer) = telnet::connect(host, port, size)?;
        let remote_resize = Some(Box::new(writer.resize_handle()) as RemoteResize);
        Self::start(
            size,
            history,
            TransportIo {
                reader: Box::new(reader),
                writer: Box::new(writer),
                master: None,
                killer: None,
                remote_resize,
                shutdown: None,
            },
        )
    }

    fn start(size: Size, history: u32, io: TransportIo) -> Result<Self> {
        let TransportIo {
            mut reader,
            mut writer,
            master,
            killer,
            remote_resize,
            shutdown,
        } = io;
        let interrupted_by_timeout = master.is_none();
        let (input, receiver) = sync_channel::<String>(64);
        let input = Arc::new(input);
        let config = Config {
            scrolling_history: history.min(25_000) as usize,
            ..Config::default()
        };
        let (updates, notifications) = async_channel::bounded(1);
        let state = Arc::new(Mutex::new(State {
            term: Term::new(config, &size, Events(Arc::downgrade(&input))),
            palette: Palette::default(),
            revision: 0,
            ended: false,
            shell_directory: None,
            bytes_read: 0,
            reads: 0,
            parse_time: Duration::ZERO,
            read_time: Duration::ZERO,
            lock_wait: Duration::ZERO,
        }));
        let track_shell_directory = shutdown.is_some();
        let terminal = Self {
            state,
            updates: updates.clone(),
            notifications,
            input: Some(input),
            master: Arc::new(Mutex::new(master)),
            killer,
            closing: Arc::new(AtomicBool::new(false)),
            remote_resize,
            shutdown,
        };
        let writer_closing = Arc::clone(&terminal.closing);
        thread::Builder::new()
            .name("relay-pty-write".into())
            .spawn(move || {
                while let Ok(text) = receiver.recv() {
                    if writer_closing.load(Ordering::Relaxed)
                        || writer.write_all(text.as_bytes()).is_err()
                    {
                        break;
                    }
                }
            })
            .map_err(native_error)?;
        let reader_state = Arc::clone(&terminal.state);
        let closing = Arc::clone(&terminal.closing);
        thread::Builder::new()
            .name("relay-pty-read".into())
            .spawn(move || {
                let mut parser = Processor::<StdSyncHandler>::new();
                let mut directory_parser =
                    track_shell_directory.then(alacritty_terminal::vte::Parser::new);
                let mut directory = shell_directory::DirectoryReport::default();
                let mut buffer = [0; 8192];
                while !interrupted_by_timeout || !closing.load(Ordering::Relaxed) {
                    let read_started = Instant::now();
                    let count = match reader.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(count) => count,
                        Err(error)
                            if matches!(
                                error.kind(),
                                std::io::ErrorKind::Interrupted
                                    | std::io::ErrorKind::TimedOut
                                    | std::io::ErrorKind::WouldBlock
                            ) =>
                        {
                            continue;
                        }
                        Err(_) => break,
                    };
                    let read_elapsed = read_started.elapsed();
                    if let Some(parser) = &mut directory_parser {
                        parser.advance(&mut directory, &buffer[..count]);
                    }
                    let lock_started = Instant::now();
                    let mut state = reader_state.lock().unwrap();
                    state.lock_wait += lock_started.elapsed();
                    state.read_time += read_elapsed;
                    let start = Instant::now();
                    parser.advance(&mut state.term, &buffer[..count]);
                    state.parse_time += start.elapsed();
                    if let Some(path) = directory.0.take() {
                        state.shell_directory = Some(path);
                    }
                    state.bytes_read += count as u64;
                    state.reads += 1;
                    state.revision += 1;
                    drop(state);
                    let _ = updates.try_send(());
                }
                let mut state = reader_state.lock().unwrap();
                parser.stop_sync(&mut state.term);
                state.ended = true;
                state.revision += 1;
                drop(state);
                let _ = updates.try_send(());
                updates.close();
            })
            .map_err(native_error)?;
        Ok(terminal)
    }
}

impl Session {
    pub fn input(&self, text: String) -> Result<bool> {
        if text.len() > MAX_INPUT_BYTES {
            return Err(anyhow!("Terminal input exceeds 64 KiB"));
        }
        let sender = self
            .input
            .as_ref()
            .ok_or_else(|| native_error("Terminal closed"))?;
        match sender.try_send(text) {
            Ok(()) => Ok(true),
            Err(TrySendError::Full(_)) => Ok(false),
            Err(TrySendError::Disconnected(_)) => Err(native_error("Terminal input closed")),
        }
    }

    pub fn resize(&self, columns: u16, rows: u16) -> Result<()> {
        let size = Size::checked(columns, rows)?;
        if let Some(master) = self.master.lock().unwrap().as_ref() {
            master.resize(size.pty()).map_err(native_error)?;
        }
        if let Some(resize) = &self.remote_resize {
            resize(size)?;
        }
        let mut state = self.state.lock().unwrap();
        if state.ended || self.closing.load(Ordering::Relaxed) {
            return Err(native_error("Terminal closed"));
        }
        state.term.resize(size);
        state.revision += 1;
        let _ = self.updates.try_send(());
        Ok(())
    }

    pub fn scroll(&self, lines: i32) {
        let mut state = self.state.lock().unwrap();
        state.term.scroll_display(Scroll::Delta(lines));
        state.revision += 1;
        let _ = self.updates.try_send(());
    }

    pub fn history_size(&self) -> u32 {
        self.state.lock().unwrap().term.grid().history_size() as u32
    }

    pub fn try_shell_directory(&self) -> Option<String> {
        self.state.try_lock().ok()?.shell_directory.clone()
    }

    pub fn notifications(&self) -> async_channel::Receiver<()> {
        self.notifications.clone()
    }

    pub fn set_palette(&self, palette: Palette) {
        let mut state = self.state.lock().unwrap();
        state.palette = palette;
        state.revision += 1;
        let _ = self.updates.try_send(());
    }

    /// Returns None while the parser owns the grid. An unchanged revision leaves
    /// the supplied cell allocation intact.
    pub fn try_snapshot(
        &self,
        previous_revision: Option<u64>,
        cells: &mut Vec<DisplayCell>,
    ) -> Result<Option<Viewport>> {
        let state = match self.state.try_lock() {
            Ok(state) => state,
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(error) => return Err(native_error(error)),
        };
        let columns = state.term.columns();
        let rows = state.term.screen_lines();
        let content = state.term.renderable_content();
        let cursor_row = content.cursor.point.line.0 + content.display_offset as i32;
        let cursor = (content.cursor.shape != CursorShape::Hidden
            && (0..rows as i32).contains(&cursor_row))
        .then_some((
            cursor_row as usize,
            content.cursor.point.column.0,
            content.cursor.shape,
        ));
        if previous_revision != Some(state.revision) {
            cells.clear();
            cells.reserve(columns * rows);
            for row in 0..rows {
                let line = Line(row as i32 - content.display_offset as i32);
                for column in 0..columns {
                    let cell = &state.term.grid()[Point::new(line, Column(column))];
                    let mut foreground = rgb(content.colors, cell.fg, &state.palette);
                    let mut background = rgb(content.colors, cell.bg, &state.palette);
                    if cell.flags.contains(CellFlags::INVERSE) {
                        std::mem::swap(&mut foreground, &mut background);
                    }
                    let mut combining = ['\0'; 4];
                    for (target, source) in
                        combining.iter_mut().zip(cell.zerowidth().unwrap_or(&[]))
                    {
                        *target = *source;
                    }
                    cells.push(DisplayCell {
                        character: cell.c,
                        foreground,
                        background,
                        flags: cell.flags,
                        combining,
                    });
                }
            }
        }
        Ok(Some(Viewport {
            revision: state.revision,
            columns,
            rows,
            cursor,
            display_offset: content.display_offset,
            history_size: state.term.grid().history_size(),
            ended: state.ended,
            mode: content.mode,
            background: rgb(
                content.colors,
                Color::Named(NamedColor::Background),
                &state.palette,
            ),
            cursor_color: rgb(
                content.colors,
                Color::Named(NamedColor::Cursor),
                &state.palette,
            ),
        }))
    }

    /// Scan history on a background executor, releasing the grid between groups
    /// so an unsuccessful search cannot block PTY parsing across the whole ring.
    pub fn find_latest(&self, query: &str) -> Option<u32> {
        if query.is_empty() {
            return None;
        }
        let needle = query.to_lowercase();
        let mut end = self.state.lock().unwrap().term.screen_lines() as i32;
        let mut lines: Vec<String> = (0..32).map(|_| String::new()).collect();
        loop {
            let (first, count) = {
                let state = self.state.lock().unwrap();
                let grid = state.term.grid();
                end = end.min(state.term.screen_lines() as i32);
                let first = (end - lines.len() as i32).max(-(grid.history_size() as i32));
                if first >= end {
                    return None;
                }
                for (row, text) in (first..end).rev().zip(&mut lines) {
                    text.clear();
                    for column in 0..state.term.columns() {
                        let cell = &grid[Point::new(Line(row), Column(column))];
                        if !cell.flags.intersects(
                            CellFlags::WIDE_CHAR_SPACER | CellFlags::LEADING_WIDE_CHAR_SPACER,
                        ) {
                            text.push(cell.c);
                            text.extend(cell.zerowidth().unwrap_or(&[]));
                        }
                    }
                }
                (first, (end - first) as usize)
            };
            for (index, text) in lines[..count].iter_mut().enumerate() {
                let matches = if text.is_ascii() {
                    text.make_ascii_lowercase();
                    text.contains(&needle)
                } else {
                    text.to_lowercase().contains(&needle)
                };
                if matches {
                    return Some((end - 1 - index as i32).saturating_neg().max(0) as u32);
                }
            }
            end = first;
        }
    }

    pub fn scroll_to(&self, offset: u32) {
        let mut state = self.state.lock().unwrap();
        let delta = offset.min(state.term.grid().history_size() as u32) as i32
            - state.term.grid().display_offset() as i32;
        state.term.scroll_display(Scroll::Delta(delta));
        state.revision += 1;
        let _ = self.updates.try_send(());
    }

    pub fn diagnostics(&self) -> TerminalDiagnostics {
        let state = self.state.lock().unwrap();
        TerminalDiagnostics {
            pty_bytes_read: state.bytes_read as f64,
            pty_reads: state.reads as f64,
            vt_parse_milliseconds: state.parse_time.as_secs_f64() * 1000.0,
            pty_read_milliseconds: state.read_time.as_secs_f64() * 1000.0,
            grid_lock_wait_milliseconds: state.lock_wait.as_secs_f64() * 1000.0,
        }
    }

    pub fn close(&mut self) {
        self.closing.store(true, Ordering::Relaxed);
        if let Some(shutdown) = self.shutdown.take() {
            shutdown();
        }
        self.input.take();
        if let Some(mut killer) = self.killer.take() {
            let master = Arc::clone(&self.master);
            thread::spawn(move || {
                let _ = killer.kill();
                let closed = master.lock().unwrap().take();
                drop(closed);
            });
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.close();
    }
}

fn rgb(colors: &Colors, color: Color, palette: &Palette) -> u32 {
    let index = match color {
        Color::Spec(rgb) => return pack(rgb.r, rgb.g, rgb.b),
        Color::Indexed(index) => usize::from(index),
        Color::Named(name) => name as usize,
    };
    if let Some(rgb) = colors[index] {
        return pack(rgb.r, rgb.g, rgb.b);
    }
    const ANSI: [u32; 16] = [
        0x000000, 0xcd0000, 0x00cd00, 0xcdcd00, 0x0000ee, 0xcd00cd, 0x00cdcd, 0xe5e5e5, 0x7f7f7f,
        0xff0000, 0x00ff00, 0xffff00, 0x5c5cff, 0xff00ff, 0x00ffff, 0xffffff,
    ];
    match index {
        0..=15 => palette.ansi[index].unwrap_or(ANSI[index]),
        16..=231 => {
            let value = index - 16;
            let steps = [0, 95, 135, 175, 215, 255];
            pack(steps[value / 36], steps[value / 6 % 6], steps[value % 6])
        }
        232..=255 => {
            let shade = 8 + 10 * (index - 232) as u8;
            pack(shade, shade, shade)
        }
        value if value == NamedColor::Background as usize => palette.background.unwrap_or(0),
        value if value == NamedColor::Cursor as usize => {
            palette.cursor.or(palette.foreground).unwrap_or(0xe5e5e5)
        }
        _ => palette.foreground.unwrap_or(0xe5e5e5),
    }
}

fn pack(red: u8, green: u8, blue: u8) -> u32 {
    u32::from(red) << 16 | u32::from(green) << 8 | u32::from(blue)
}
