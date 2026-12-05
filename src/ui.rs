//! Minimal monochrome TUI rendering.

use crate::app::{App, FocusPane, MatchDetails};
use crate::dsp::WarpMode;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{
    Block, Borders, Clear, Gauge, List, ListItem, Padding, Paragraph, Wrap,
};
use ratatui::Frame;

const TEXT: Color = Color::White;
const SECONDARY: Color = Color::Gray;
const MUTED: Color = Color::DarkGray;
const ACCENT: Color = Color::Cyan;

const SPECTRUM_GLYPHS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

fn spinner(app: &App) -> &'static str {
    SPINNER[app.spinner as usize % SPINNER.len()]
}

pub fn draw(frame: &mut Frame, app: &App) {
    let area = frame.area();
    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(10),
        Constraint::Min(5),
        Constraint::Length(1),
    ])
    .split(area);

    draw_header(frame, chunks[0], app);
    draw_rule(frame, chunks[1]);
    draw_hero(frame, chunks[2], app);

    let lower = Layout::horizontal([Constraint::Percentage(38), Constraint::Percentage(62)])
        .split(chunks[3]);
    draw_spectrum(frame, lower[0], app);
    draw_tabs(frame, lower[1], app);
    draw_footer(frame, chunks[4], app);

    if let Some((message, _)) = &app.toast {
        draw_toast(frame, area, message);
    }
    if let Some(index) = &app.indexing {
        draw_progress(frame, area, index.done, index.total, &index.current);
    }
    if let Some(prompt) = &app.prompt {
        draw_prompt(frame, area, &prompt.input);
    }
}

fn status_text(app: &App) -> (String, Color) {
    if app.matching {
        (
            format!(
                "{} Scanning [{}]",
                spinner(app),
                app.input_mode.label()
            ),
            ACCENT,
        )
    } else if app.listening {
        (
            format!("● Listening [{}]", app.input_mode.label()),
            TEXT,
        )
    } else {
        (format!("○ Paused [{}]", app.input_mode.label()), MUTED)
    }
}

fn warp_text(warp: WarpMode) -> &'static str {
    match warp {
        WarpMode::Normal => "Normal",
        WarpMode::SpedUp => "Sped-up",
        WarpMode::Slowed => "Slowed",
        WarpMode::AllWarps => "All warps",
    }
}

fn draw_header(frame: &mut Frame, area: Rect, app: &App) {
    let (status, color) = status_text(app);
    let line = Line::from(vec![
        Span::styled(
            "KLANG",
            Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
        ),
        Span::styled("  ·  ", Style::default().fg(MUTED)),
        Span::styled(status, Style::default().fg(color)),
        Span::styled("  ·  ", Style::default().fg(MUTED)),
        Span::styled(warp_text(app.warp), Style::default().fg(SECONDARY)),
        Span::styled("  ·  ", Style::default().fg(MUTED)),
        Span::styled(
            format!("{} indexed", app.track_count),
            Style::default().fg(MUTED),
        ),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

fn draw_rule(frame: &mut Frame, area: Rect) {
    let line = Line::from(Span::styled(
        "─".repeat(area.width as usize),
        Style::default().fg(MUTED),
    ));
    frame.render_widget(Paragraph::new(line), area);
}

fn meter_spans(label: &str, level: f32) -> Vec<Span<'static>> {
    let width = 10usize;
    let filled = ((level.clamp(0.0, 1.0) * width as f32).round() as usize).min(width);
    let bar: String = "█".repeat(filled) + &"░".repeat(width - filled);
    vec![
        Span::styled(format!("{label:<8}"), Style::default().fg(MUTED)),
        Span::styled(bar, Style::default().fg(TEXT)),
        Span::styled(
            format!(" {:>3}%", (level.clamp(0.0, 1.0) * 100.0).round() as u32),
            Style::default().fg(MUTED),
        ),
    ]
}

fn meters_line(app: &App) -> Line<'static> {
    let mut spans = Vec::new();
    if app.input_mode.desktop_enabled() {
        spans.extend(meter_spans("Desktop", app.desktop_level));
    }
    if app.input_mode.desktop_enabled() && app.input_mode.mic_enabled() {
        spans.push(Span::raw("   "));
    }
    if app.input_mode.mic_enabled() {
        spans.extend(meter_spans("Mic", app.mic_level));
    }
    Line::from(spans)
}

fn hero_lines(app: &App) -> Vec<Line<'static>> {
    let mut lines = vec![Line::from("")];
    if let Some(details) = &app.details {
        lines.push(Line::from(Span::styled(
            details.title.clone(),
            Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(Span::styled(
            details.artist.clone(),
            Style::default().fg(SECONDARY),
        )));
        lines.push(Line::from(Span::styled(
            album_line(details),
            Style::default().fg(MUTED),
        )));
        lines.push(Line::from(""));

        let lane = details
            .heard_on
            .map(|lane| format!(" · via {}", lane.label()))
            .unwrap_or_default();
        let tag = if details.source.starts_with("Local DB") {
            format!(
                "Local DB · {:.0}%{}",
                (details.confidence * 100.0).clamp(0.0, 100.0),
                lane
            )
        } else {
            format!("{}{}", details.source, lane)
        };
        lines.push(Line::from(Span::styled(tag, Style::default().fg(ACCENT))));
        lines.push(Line::from(vec![
            Span::styled("[y]", Style::default().fg(SECONDARY)),
            Span::styled(" Copy    ", Style::default().fg(MUTED)),
            Span::styled("[l]", Style::default().fg(SECONDARY)),
            Span::styled(" Lyrics    ", Style::default().fg(MUTED)),
            Span::styled("[x]", Style::default().fg(SECONDARY)),
            Span::styled(" Hook", Style::default().fg(MUTED)),
        ]));
        return lines;
    }

    if app.matching {
        lines.push(Line::from(Span::styled(
            format!(
                "{} Scanning {} audio…",
                spinner(app),
                app.input_mode.label()
            ),
            Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(Span::styled(
            "Checking the local library and Shazam in parallel.",
            Style::default().fg(MUTED),
        )));
    } else if app.listening {
        lines.push(Line::from(Span::styled(
            format!("Listening to {} audio", app.input_mode.label()),
            Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(Span::styled(
            "Play a song, or press Enter to scan now.",
            Style::default().fg(MUTED),
        )));
    } else {
        lines.push(Line::from(Span::styled(
            "Paused",
            Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(Span::styled(
            "Press Space to start listening to Desktop + Mic.",
            Style::default().fg(MUTED),
        )));
    }
    lines.push(Line::from(""));
    lines.push(meters_line(app));
    lines
}

fn album_line(details: &MatchDetails) -> String {
    match (&details.album, &details.year) {
        (Some(album), Some(year)) => format!("{album} · {year}"),
        (Some(album), None) => album.clone(),
        (None, Some(year)) => year.clone(),
        (None, None) => "—".to_string(),
    }
}

fn draw_hero(frame: &mut Frame, area: Rect, app: &App) {
    let block = Block::default()
        .borders(Borders::BOTTOM)
        .border_style(Style::default().fg(MUTED))
        .padding(Padding::horizontal(2));
    frame.render_widget(Paragraph::new(Text::from(hero_lines(app))).block(block), area);
}

fn draw_spectrum(frame: &mut Frame, area: Rect, app: &App) {
    let block = Block::default()
        .borders(Borders::TOP)
        .border_style(Style::default().fg(MUTED))
        .title(Span::styled(" SPECTRUM ", Style::default().fg(MUTED)))
        .padding(Padding::horizontal(1));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height == 0 {
        return;
    }

    let spans: Vec<Span> = app
        .spectrum
        .iter()
        .map(|level| {
            let idx = ((*level).clamp(0.0, 1.0) * 7.0).round() as usize;
            let color = if *level > 0.66 {
                TEXT
            } else if *level > 0.33 {
                SECONDARY
            } else {
                MUTED
            };
            Span::styled(
                SPECTRUM_GLYPHS[idx.min(7)].to_string(),
                Style::default().fg(color),
            )
        })
        .collect();
    let mut lines = vec![Line::from(spans)];
    if inner.height > 1 {
        lines.push(Line::from(Span::styled(
            "32-band input level",
            Style::default().fg(MUTED),
        )));
    }
    frame.render_widget(Paragraph::new(Text::from(lines)), inner);
}

fn tabs_line(app: &App) -> Line<'static> {
    let mut spans = Vec::new();
    for (i, pane) in [FocusPane::Details, FocusPane::Lyrics, FocusPane::History]
        .into_iter()
        .enumerate()
    {
        if i > 0 {
            spans.push(Span::raw("   "));
        }
        let style = if app.focus == pane {
            Style::default()
                .fg(TEXT)
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
        } else {
            Style::default().fg(MUTED)
        };
        spans.push(Span::styled(pane.label(), style));
    }
    Line::from(spans)
}

fn draw_tabs(frame: &mut Frame, area: Rect, app: &App) {
    let rows = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(0),
    ])
    .split(area);
    frame.render_widget(Paragraph::new(tabs_line(app)), rows[0]);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            "─".repeat(rows[1].width as usize),
            Style::default().fg(MUTED),
        ))),
        rows[1],
    );
    match app.focus {
        FocusPane::Details => draw_details(frame, rows[2], app),
        FocusPane::Lyrics => draw_lyrics(frame, rows[2], app),
        FocusPane::History => draw_history(frame, rows[2], app),
    }
}

fn label_span(label: &str) -> Span<'static> {
    Span::styled(format!("{label:<12}"), Style::default().fg(MUTED))
}

fn detail_value(value: impl Into<String>) -> Span<'static> {
    Span::styled(value.into(), Style::default().fg(SECONDARY))
}

fn draw_details(frame: &mut Frame, area: Rect, app: &App) {
    let Some(details) = &app.details else {
        let hint = Paragraph::new(Text::from(vec![
            Line::from(""),
            Line::from(Span::styled(
                "No match yet.",
                Style::default().fg(SECONDARY),
            )),
            Line::from(Span::styled(
                "Press Enter to scan the current audio.",
                Style::default().fg(MUTED),
            )),
        ]));
        frame.render_widget(hint, area);
        return;
    };

    let mut lines = vec![
        Line::from(vec![
            label_span("Artist"),
            detail_value(details.artist.clone()),
        ]),
        Line::from(vec![
            label_span("Album"),
            detail_value(details.album.clone().unwrap_or_else(|| "—".into())),
        ]),
        Line::from(vec![
            label_span("Year"),
            detail_value(details.year.clone().unwrap_or_else(|| "—".into())),
        ]),
        Line::from(vec![
            label_span("ISRC"),
            detail_value(details.isrc.clone().unwrap_or_else(|| "—".into())),
        ]),
    ];
    if let Some(genre) = &details.genre {
        lines.push(Line::from(vec![
            label_span("Genre"),
            detail_value(genre.clone()),
        ]));
    }
    lines.push(Line::from(vec![
        label_span("Source"),
        Span::styled(details.source.clone(), Style::default().fg(ACCENT)),
    ]));
    lines.push(Line::from(vec![
        label_span("Confidence"),
        detail_value(format!("{:.1}%", details.confidence * 100.0)),
    ]));
    lines.push(Line::from(vec![
        label_span("Offset"),
        detail_value(format!(
            "{} frames ({:+.2}s)",
            details.offset_frames, details.offset_secs
        )),
    ]));
    lines.push(Line::from(vec![
        label_span("Warp"),
        detail_value(details.warp_label.clone()),
    ]));
    lines.push(Line::from(vec![
        label_span("Coherence"),
        detail_value(format!(
            "{} / {} hashes",
            details.matched_hashes, details.query_hashes
        )),
    ]));
    lines.push(Line::from(vec![
        label_span("Duration"),
        detail_value(if details.duration_secs > 0.0 {
            format!("{:.1}s", details.duration_secs)
        } else {
            "—".to_string()
        }),
    ]));
    if let Some(cover) = &details.cover_url {
        let short: String = cover.chars().take(48).collect();
        lines.push(Line::from(vec![
            label_span("Artwork"),
            Span::styled(short, Style::default().fg(MUTED)),
        ]));
    }
    lines.push(Line::from(vec![
        label_span("Matched"),
        detail_value(pretty_time(&details.matched_at)),
    ]));
    frame.render_widget(
        Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false }),
        area,
    );
}

fn pretty_time(value: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(value)
        .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|_| value.to_string())
}

fn draw_history(frame: &mut Frame, area: Rect, app: &App) {
    if app.history.is_empty() {
        let hint = Paragraph::new(Text::from(vec![
            Line::from(""),
            Line::from(Span::styled(
                "History is empty.",
                Style::default().fg(SECONDARY),
            )),
            Line::from(Span::styled(
                "Recognized tracks are saved to SQLite automatically.",
                Style::default().fg(MUTED),
            )),
        ]))
        .wrap(Wrap { trim: true });
        frame.render_widget(hint, area);
        return;
    }
    let visible = area.height.max(1) as usize;
    let offset = app.history_scroll.min(app.history.len().saturating_sub(1));
    let items: Vec<ListItem> = app
        .history
        .iter()
        .skip(offset)
        .take(visible)
        .map(|entry| {
            let first = Line::from(vec![
                Span::styled(
                    format!("{} #{:<3}  ", pretty_time(&entry.matched_at), entry.id),
                    Style::default().fg(MUTED),
                ),
                Span::styled(
                    format!("{} — {}", entry.title, entry.artist),
                    Style::default().fg(TEXT),
                ),
            ]);
            let second = Line::from(vec![
                Span::raw("               "),
                Span::styled(
                    format!(
                        "{} · {:.0}%{}{}",
                        entry.source,
                        entry.confidence * 100.0,
                        if entry.album.is_empty() {
                            String::new()
                        } else {
                            format!(" · {}", entry.album)
                        },
                        if entry.lyrics.is_some() { " · ♪" } else { "" }
                    ),
                    Style::default().fg(MUTED),
                ),
            ]);
            ListItem::new(vec![first, second])
        })
        .collect();
    frame.render_widget(List::new(items), area);
}

fn draw_lyrics(frame: &mut Frame, area: Rect, app: &App) {
    let Some(lyrics) = &app.lyrics else {
        let hint = Paragraph::new(Text::from(vec![
            Line::from(""),
            Line::from(Span::styled(
                "No lyrics yet.",
                Style::default().fg(SECONDARY),
            )),
            Line::from(Span::styled(
                "LRCLIB results appear after a successful match.",
                Style::default().fg(MUTED),
            )),
        ]))
        .wrap(Wrap { trim: true });
        frame.render_widget(hint, area);
        return;
    };

    let rows: Vec<(Option<f64>, String)> = if lyrics.lines.is_empty() {
        lyrics
            .plain
            .lines()
            .map(|line| (None, line.to_string()))
            .collect()
    } else {
        lyrics
            .lines
            .iter()
            .map(|line| (line.timestamp, line.text.clone()))
            .collect()
    };

    let mut lines = Vec::with_capacity(rows.len() + 1);
    lines.push(Line::from(Span::styled(
        if lyrics.synced {
            "SYNCED"
        } else {
            "PLAIN"
        },
        Style::default().fg(MUTED),
    )));
    lines.push(Line::from(""));
    for (timestamp, text) in rows {
        let prefix = timestamp
            .map(|t| {
                let mins = (t / 60.0).floor() as u64;
                let secs = t - mins as f64 * 60.0;
                format!("[{mins:02}:{secs:05.2}] ")
            })
            .unwrap_or_default();
        if prefix.is_empty() {
            lines.push(Line::from(Span::styled(text, Style::default().fg(SECONDARY))));
        } else {
            lines.push(Line::from(vec![
                Span::styled(prefix, Style::default().fg(MUTED)),
                Span::styled(text, Style::default().fg(SECONDARY)),
            ]));
        }
    }
    frame.render_widget(
        Paragraph::new(Text::from(lines))
            .scroll((app.lyrics_scroll as u16, 0))
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn draw_footer(frame: &mut Frame, area: Rect, _app: &App) {
    let keys = [
        ("Space", "pause"),
        ("Enter", "scan"),
        ("s", "source"),
        ("w", "warp"),
        ("y", "copy"),
        ("i", "index"),
        ("q", "quit"),
    ];
    let mut spans = Vec::with_capacity(keys.len() * 3);
    for (i, (key, action)) in keys.iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled(" · ", Style::default().fg(MUTED)));
        }
        spans.push(Span::styled(*key, Style::default().fg(SECONDARY)));
        spans.push(Span::styled(format!(" {action}"), Style::default().fg(MUTED)));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn draw_toast(frame: &mut Frame, area: Rect, message: &str) {
    let width = (message.chars().count() as u16 + 6)
        .max(20)
        .min(area.width.saturating_sub(4));
    if area.height < 4 || width == 0 {
        return;
    }
    let rect = Rect::new(
        area.x + area.width.saturating_sub(width) / 2,
        area.y + area.height.saturating_sub(3),
        width,
        1,
    );
    frame.render_widget(Clear, rect);
    let text = Paragraph::new(Line::from(Span::styled(
        truncate(message, width.saturating_sub(3) as usize),
        Style::default().fg(ACCENT),
    )));
    frame.render_widget(text, rect);
}

fn centered_rect(area: Rect, width_pct: u16, height: u16) -> Rect {
    let width = (area.width * width_pct / 100)
        .max(20)
        .min(area.width.saturating_sub(2));
    let height = height.min(area.height.saturating_sub(2)).max(3);
    let x = area.x + area.width.saturating_sub(width) / 2;
    let y = area.y + area.height.saturating_sub(height) / 2;
    Rect::new(x, y, width, height)
}

fn draw_prompt(frame: &mut Frame, area: Rect, input: &str) {
    let rect = centered_rect(area, 72, 5);
    frame.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(MUTED))
        .title(Span::styled(
            " Index local music directory ",
            Style::default().fg(SECONDARY),
        ));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    let text = Text::from(vec![
        Line::from(vec![
            Span::styled("> ", Style::default().fg(MUTED)),
            Span::styled(input.to_string(), Style::default().fg(TEXT)),
            Span::styled("▏", Style::default().fg(ACCENT)),
        ]),
        Line::from(Span::styled(
            "Enter to index · Esc to cancel",
            Style::default().fg(MUTED),
        )),
    ]);
    frame.render_widget(Paragraph::new(text).wrap(Wrap { trim: false }), inner);
}

fn draw_progress(frame: &mut Frame, area: Rect, done: usize, total: usize, current: &str) {
    if area.height < 4 || area.width < 24 {
        return;
    }
    let width = area.width.min(68);
    let rect = Rect::new(
        area.x + area.width.saturating_sub(width) / 2,
        area.y + area.height.saturating_sub(4),
        width,
        3,
    );
    frame.render_widget(Clear, rect);
    let ratio = if total == 0 {
        0.0
    } else {
        (done as f64 / total as f64).clamp(0.0, 1.0)
    };
    let label = if total == 0 {
        "Scanning…".to_string()
    } else {
        format!("{done}/{total} · {}", truncate(current, 40))
    };
    let gauge = Gauge::default()
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(MUTED))
                .title(Span::styled(
                    " Indexing ",
                    Style::default().fg(SECONDARY),
                )),
        )
        .gauge_style(Style::default().fg(SECONDARY))
        .ratio(ratio)
        .label(Span::styled(label, Style::default().fg(TEXT)));
    frame.render_widget(gauge, rect);
}

fn truncate(value: &str, max: usize) -> String {
    if value.chars().count() <= max {
        value.to_string()
    } else {
        let mut out: String = value.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}
