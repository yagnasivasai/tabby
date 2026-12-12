use std::collections::HashMap;

use napi::bindgen_prelude::{AsyncTask, Buffer};
use napi::{Env, Error, Result, Status, Task};
use napi_derive::napi;
use tabby_terminal_core::{DisplayCell, Session, Size, TermMode, MAX_INPUT_BYTES};

const HEADER_WORDS: usize = 6;
const CELL_WORDS: usize = 8;

#[napi]
pub struct NativeTerminal {
    session: Session,
    scratch: Vec<DisplayCell>,
    previous: Vec<DisplayCell>,
    revision: Option<u64>,
}

#[napi(object)]
pub struct TerminalDiagnostics {
    pub pty_bytes_read: f64,
    pub pty_reads: f64,
    pub vt_parse_milliseconds: f64,
}

pub struct Launch {
    executable: String,
    args: Vec<String>,
    cwd: String,
    size: Size,
    history: u32,
    environment: Option<HashMap<String, String>>,
}

fn native_error(error: impl std::fmt::Display) -> Error {
    Error::from_reason(error.to_string())
}

fn checked_size(columns: u16, rows: u16) -> Result<Size> {
    Size::checked(columns, rows).map_err(|error| Error::new(Status::InvalidArg, error.to_string()))
}

impl Task for Launch {
    type Output = NativeTerminal;
    type JsValue = NativeTerminal;

    fn compute(&mut self) -> Result<Self::Output> {
        let session = Session::open(
            std::mem::take(&mut self.executable),
            std::mem::take(&mut self.args),
            std::mem::take(&mut self.cwd),
            self.size,
            self.history,
            self.environment.take(),
        )
        .map_err(native_error)?;
        Ok(NativeTerminal {
            session,
            scratch: Vec::new(),
            previous: Vec::new(),
            revision: None,
        })
    }

    fn resolve(&mut self, _: Env, terminal: Self::Output) -> Result<Self::JsValue> {
        Ok(terminal)
    }
}

#[napi]
pub fn open_terminal(
    executable: String,
    args: Vec<String>,
    cwd: String,
    columns: u16,
    rows: u16,
    history: u32,
    environment: Option<HashMap<String, String>>,
) -> Result<AsyncTask<Launch>> {
    Ok(AsyncTask::new(Launch {
        executable,
        args,
        cwd,
        size: checked_size(columns, rows)?,
        history,
        environment,
    }))
}

#[napi]
impl NativeTerminal {
    #[napi]
    pub fn input(&self, text: String) -> Result<bool> {
        if text.len() > MAX_INPUT_BYTES {
            return Err(Error::new(
                Status::InvalidArg,
                "Terminal input exceeds 64 KiB",
            ));
        }
        self.session.input(text).map_err(native_error)
    }

    #[napi]
    pub fn resize(&mut self, columns: u16, rows: u16) -> Result<()> {
        checked_size(columns, rows)?;
        self.session.resize(columns, rows).map_err(native_error)?;
        self.previous.clear();
        self.revision = None;
        Ok(())
    }

    #[napi]
    pub fn scroll(&self, lines: i32) {
        self.session.scroll(lines);
    }

    #[napi]
    pub fn history_size(&self) -> u32 {
        self.session.history_size()
    }

    #[napi]
    pub fn diagnostics(&self) -> TerminalDiagnostics {
        let stats = self.session.diagnostics();
        TerminalDiagnostics {
            pty_bytes_read: stats.pty_bytes_read,
            pty_reads: stats.pty_reads,
            vt_parse_milliseconds: stats.vt_parse_milliseconds,
        }
    }

    #[napi]
    pub fn read_viewport(&mut self, mut destination: Buffer) -> Result<i32> {
        let Some(view) = self
            .session
            .try_snapshot(self.revision, &mut self.scratch)
            .map_err(native_error)?
        else {
            return Ok(-1);
        };
        let row_words = 1 + view.columns * CELL_WORDS;
        if destination.len() < (HEADER_WORDS + view.rows * row_words) * 4 {
            return Err(Error::new(
                Status::InvalidArg,
                "Viewport buffer is too small",
            ));
        }
        let (cursor_row, cursor_column) = view
            .cursor
            .map_or((u32::MAX, 0), |(row, col, _)| (row as u32, col as u32));
        write_words(
            &mut destination,
            &[
                cursor_row,
                cursor_column,
                view.display_offset as u32,
                view.history_size as u32,
                u32::from(view.ended)
                    | (u32::from(view.mode.contains(TermMode::BRACKETED_PASTE)) << 1)
                    | (u32::from(view.mode.contains(TermMode::ALT_SCREEN)) << 2)
                    | (u32::from(view.mode.contains(TermMode::APP_CURSOR)) << 3),
                view.revision as u32,
            ],
        );
        if self.revision == Some(view.revision) {
            return Ok(0);
        }
        let mut changed = 0;
        for (row, cells) in self.scratch.chunks_exact(view.columns).enumerate() {
            let first = row * view.columns;
            if self.previous.get(first..first + view.columns) == Some(cells) {
                continue;
            }
            let start = (HEADER_WORDS + changed * row_words) * 4;
            write_words(&mut destination[start..start + 4], &[row as u32]);
            for (column, cell) in cells.iter().enumerate() {
                let start = start + 4 + column * CELL_WORDS * 4;
                write_words(
                    &mut destination[start..start + CELL_WORDS * 4],
                    &[
                        cell.character as u32,
                        cell.foreground,
                        cell.background,
                        u32::from(cell.flags.bits()),
                        cell.combining[0] as u32,
                        cell.combining[1] as u32,
                        cell.combining[2] as u32,
                        cell.combining[3] as u32,
                    ],
                );
            }
            changed += 1;
        }
        std::mem::swap(&mut self.previous, &mut self.scratch);
        self.revision = Some(view.revision);
        Ok(changed as i32)
    }

    #[napi]
    pub fn close(&mut self) {
        self.session.close();
    }
}

fn write_words(output: &mut [u8], words: &[u32]) {
    for (bytes, word) in output.as_chunks_mut::<4>().0.iter_mut().zip(words) {
        *bytes = word.to_le_bytes();
    }
}
