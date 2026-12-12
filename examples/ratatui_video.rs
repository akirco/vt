use std::io;
use std::time::Duration;

use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Frame;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};

use vt::protocol::determine_protocol;
use vt::ratatui::{VideoOptions, VideoPlayer, VideoPlayerState};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let audio = args.iter().any(|arg| arg == "--audio");
    args.retain(|arg| arg != "--audio");
    let path = args
        .first()
        .cloned()
        .ok_or("usage: ratatui-video <video> [protocol] [--audio]")?;
    let protocol = determine_protocol(args.get(1).map(String::as_str));

    // Open before entering raw mode: the kitty shared-memory probe reads the
    // terminal's reply from stdin, and the event loop must not own it yet.
    let mut state = VideoPlayerState::open_with(
        &path,
        VideoOptions {
            protocol,
            audio,
            ..VideoOptions::default()
        },
    )?;

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    let player = VideoPlayer::new();

    loop {
        terminal.draw(|frame| draw(frame, &mut state, player))?;
        state.flush_overlay();

        if event::poll(Duration::from_millis(16))?
            && let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
        {
            match key.code {
                KeyCode::Char('q') | KeyCode::Esc => break,
                KeyCode::Char(' ') => state.toggle_pause(),
                _ => {}
            }
        }
    }

    state.stop();
    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    Ok(())
}

fn draw(frame: &mut Frame, state: &mut VideoPlayerState, player: VideoPlayer) {
    let area = frame.area();
    let [content, status_area] =
        Layout::vertical([Constraint::Min(3), Constraint::Length(1)]).areas(area);

    // A smaller, centered picture with an external border.
    let video_width = (u32::from(content.width) * 60 / 100)
        .max(20)
        .min(u32::from(content.width)) as u16;
    let video_height = (u32::from(content.height) * 60 / 100)
        .max(8)
        .min(u32::from(content.height)) as u16;
    let video_area = Rect::new(
        content.x + (content.width - video_width) / 2,
        content.y + (content.height - video_height) / 2,
        video_width,
        video_height,
    );

    let block = Block::default().borders(Borders::ALL).title(" vt ");
    let inner = block.inner(video_area);
    frame.render_widget(block, video_area);
    frame.render_stateful_widget(player, inner, state);

    let mut status = if let Some(error) = state.error() {
        format!("error: {error}")
    } else if state.is_paused() {
        "paused · space resume · q quit".to_string()
    } else if state.is_finished() {
        "ended · q quit".to_string()
    } else {
        "space pause · q quit".to_string()
    };
    if let Some(notice) = state.notice() {
        status = format!("{notice} · {status}");
    }
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            status,
            Style::default().fg(Color::DarkGray),
        ))),
        status_area,
    );
}
