use gpui_kit::*;
use relay_terminal_core::{CellFlags, CursorShape, DisplayCell, Session, Viewport};
use std::{cell::RefCell, rc::Rc, sync::Arc};

pub const CELL_WIDTH: Pixels = px(8.4);
pub const ROW_HEIGHT: Pixels = px(19.);
const FONT_SIZE: Pixels = px(14.);
const GUTTER: Pixels = px(6.);

fn grid_bounds(bounds: Bounds<Pixels>) -> Bounds<Pixels> {
    let inset = GUTTER
        .min(bounds.size.width / 2.)
        .min(bounds.size.height / 2.);
    bounds.inset(inset)
}
pub(crate) fn grid_size(bounds: Bounds<Pixels>) -> relay_terminal_core::Size {
    let bounds = grid_bounds(bounds);
    relay_terminal_core::Size {
        columns: ((bounds.size.width / CELL_WIDTH) as u16).clamp(2, 500),
        rows: ((bounds.size.height / ROW_HEIGHT) as u16).clamp(1, 300),
    }
}

pub const SMOKE_MARKER: &str = "__RELAY_GPUI_SMOKE__";

#[derive(Default)]
pub struct Frame {
    pub viewport: Option<Viewport>,
    pub cells: Vec<DisplayCell>,
    pub bounds: Option<Bounds<Pixels>>,
    resizing: bool,
    requested_size: Option<(u16, u16)>,
    smoke_reported: bool,
}

pub struct TerminalElement {
    pub session: Arc<Session>,
    pub frame: Rc<RefCell<Frame>>,
    pub selection: Option<(usize, usize)>,
    pub smoke: bool,
}

impl Element for TerminalElement {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let style = Style {
            size: size(relative(1.).into(), relative(1.).into()),
            ..Style::default()
        };
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let mut frame = self.frame.borrow_mut();
        let size = grid_size(bounds);
        let bounds = grid_bounds(bounds);
        frame.bounds = Some(bounds);
        let revision = frame.viewport.map(|view| view.revision);
        match self.session.try_snapshot(revision, &mut frame.cells) {
            Ok(Some(view)) => frame.viewport = Some(view),
            Ok(None) => window.request_animation_frame(),
            Err(error) => eprintln!("Terminal snapshot: {error}"),
        }
        let desired = (size.columns, size.rows);
        if !frame.resizing
            && frame.requested_size != Some(desired)
            && frame.viewport.is_some_and(|view| {
                !view.ended
                    && (view.columns, view.rows) != (usize::from(desired.0), usize::from(desired.1))
            })
        {
            frame.resizing = true;
            frame.requested_size = Some(desired);
            let frame = self.frame.clone();
            let session = Arc::downgrade(&self.session);
            let resize = cx.background_executor().spawn(async move {
                if let Some(session) = session.upgrade() {
                    session.resize(desired.0, desired.1)
                } else {
                    Ok(())
                }
            });
            window
                .spawn(cx, async move |cx| {
                    if let Err(error) = resize.await {
                        eprintln!("Terminal resize: {error}");
                    }
                    frame.borrow_mut().resizing = false;
                    let _ = cx.update(|window, _| window.refresh());
                })
                .detach();
        }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let mut frame = self.frame.borrow_mut();
        if self.smoke
            && !frame.smoke_reported
            && let Some(view) = frame.viewport
            && frame.cells.chunks_exact(view.columns).any(|row| {
                row.iter()
                    .take(SMOKE_MARKER.len())
                    .map(|cell| cell.character)
                    .eq(SMOKE_MARKER.chars())
            })
        {
            frame.smoke_reported = true;
            window.on_next_frame(|_, cx| {
                println!("GPUI painted the ConPTY smoke marker");
                cx.quit();
            });
        }
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            let default_background = frame
                .viewport
                .map_or(crate::appearance::TERMINAL_BACKGROUND, |view| {
                    view.background
                });
            window.paint_quad(fill(bounds, rgb(default_background)));
            let bounds = grid_bounds(bounds);
            let Some(view) = frame.viewport else { return };
            let font = crate::appearance::terminal_font(cx);
            let mut text = String::with_capacity(view.columns);
            for (row, cells) in frame.cells.chunks_exact(view.columns).enumerate() {
                let index = row * view.columns;
                let y = bounds.origin.y + ROW_HEIGHT * row as f32;
                paint_row(
                    window,
                    cx,
                    point(bounds.origin.x, y),
                    cells,
                    &font,
                    &mut text,
                    default_background,
                    index,
                    self.selection,
                );
            }
            if let Some((row, col, shape)) = view.cursor {
                let origin = point(
                    bounds.origin.x + CELL_WIDTH * col as f32,
                    bounds.origin.y + ROW_HEIGHT * row as f32,
                );
                let cursor = match shape {
                    CursorShape::Beam => Bounds::new(origin, size(px(2.), ROW_HEIGHT)),
                    CursorShape::Underline => Bounds::new(
                        point(origin.x, origin.y + ROW_HEIGHT - px(2.)),
                        size(CELL_WIDTH, px(2.)),
                    ),
                    _ => Bounds::new(origin, size(CELL_WIDTH, ROW_HEIGHT)),
                };
                window.paint_quad(fill(cursor, rgba((view.cursor_color << 8) | 0x80)));
            }
        });
    }
}

fn paint_row(
    window: &mut Window,
    cx: &mut App,
    origin: Point<Pixels>,
    cells: &[DisplayCell],
    base_font: &Font,
    text: &mut String,
    default_background: u32,
    first: usize,
    selection: Option<(usize, usize)>,
) {
    let background = |column: usize| {
        if selection.is_some_and(|(start, end)| (start..=end).contains(&(first + column))) {
            0x294969
        } else {
            cells[column].background
        }
    };
    let mut column = 0;
    while column < cells.len() {
        let start = column;
        let color = background(start);
        column += 1;
        while column < cells.len() && background(column) == color {
            column += 1;
        }
        if color != default_background {
            window.paint_quad(fill(
                Bounds::new(
                    point(origin.x + CELL_WIDTH * start as f32, origin.y),
                    size(CELL_WIDTH * (column - start) as f32, ROW_HEIGHT),
                ),
                rgb(color),
            ));
        }
    }

    let mut column = 0;
    while let Some(cell) = cells.get(column).copied() {
        let start = column;
        column += 1;
        if cell.is_spacer()
            || cell.flags.contains(CellFlags::HIDDEN)
            || cell.character == ' ' && cell.combining[0] == '\0'
        {
            continue;
        }
        text.clear();
        cell.append_text(text);
        if cell.character.is_ascii() && cell.combining[0] == '\0' {
            while let Some(next) = cells.get(column).copied() {
                if !next.character.is_ascii()
                    || next.combining[0] != '\0'
                    || next.foreground != cell.foreground
                    || next.flags != cell.flags
                {
                    break;
                }
                next.append_text(text);
                column += 1;
            }
        }
        let mut font = base_font.clone();
        if cell.flags.contains(CellFlags::BOLD) {
            font.weight = FontWeight::BOLD;
        }
        if cell.flags.contains(CellFlags::ITALIC) {
            font.style = FontStyle::Italic;
        }
        let color = rgb(cell.foreground).into();
        let run = TextRun {
            len: text.len(),
            font,
            color,
            background_color: None,
            underline: cell
                .flags
                .contains(CellFlags::UNDERLINE)
                .then(|| UnderlineStyle {
                    color: Some(color),
                    thickness: px(1.),
                    wavy: false,
                }),
            strikethrough: None,
        };
        let line = window.text_system().shape_line(
            text.as_str().into(),
            FONT_SIZE,
            &[run],
            text.is_ascii().then_some(CELL_WIDTH),
        );
        let _ = line.paint(
            point(origin.x + CELL_WIDTH * start as f32, origin.y),
            ROW_HEIGHT,
            TextAlign::Left,
            None,
            window,
            cx,
        );
    }
}
