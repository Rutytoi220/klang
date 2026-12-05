//! Ratatui rendering layer.

use crate::app::{App, FocusPane, MatchDetails};
use crate::dsp::{HOP_SIZE, SAMPLE_RATE};
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols::Marker;
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::canvas::{Canvas, Line as CanvasLine, Points};
use ratatui::widgets::{Block, Borders, Clear, Gauge, List, ListItem, Paragraph, Wrap};
use ratatui::Frame;

const ACCENT: Color = Color::Rgb(0, 226, 214);
const ACCENT_DIM: Color = Color::Rgb(0, 140, 150);
const MAGENTA: Color = Color::Rgb(255, 92, 200);
const YELLOW: Color = Color::Rgb(255, 210, 92);
const GREEN: Color = Color::Rgb(120, 230, 130);
const RED: Color = Color::Rgb(255, 105, 105);
const MUTED: Color = Color::Rgb(120, 128, 140);
const PANEL: Color = Color::Rgb(24, 26, 34);

pub fn draw(frame: &mut Frame, app: &App) {
    let area = frame.area();
    let chunks = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(8),
        Constraint::Length(3),
    ])
    .split(area);

    draw_header(frame, chunks[0], app);

    let body = Layout::horizontal([Constraint::Percentage(42), Constraint::Percentage(58)])
        .split(chunks[1]);
    draw_signal(frame, body[0], app);
    draw_right(frame, body[1], app);
    draw_footer(frame, chunks[2], app);

    if let Some(index) = &app.indexing {
        draw_progress(frame, area, index.done, index.total, &index.current);
    }
    if let Some(prompt) = &app.prompt {
        draw_prompt(frame, area, &prompt.input);
    }
}

fn badge(text: &str, color: Color) -> Span<'static> {
    Span::styled(
        format!(" {text} "),
        Style::default()
            .fg(Color::Black)
            .bg(color)
            .add_modifier(Modifier::BOLD),
    )
}

fn draw_header(frame: &mut Frame, area: Rect, app: &App) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(ACCENT_DIM))
        .style(Style::default().bg(PANEL));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let listen_color = if app.matching {
        YELLOW
    } else if app.listening {
        GREEN
    } else {
        MUTED
    };
    let listen_text = if app.matching {
        "MATCHING…"
    } else if app.listening {
        "LIVE"
    } else {
        "PAUSED"
    };
    let source_color = match app.source {
        crate::audio::Source::DesktopMonitor => MAGENTA,
        crate::audio::Source::Microphone => GREEN,
        crate::audio::Source::FileInput => ACCENT,
    };

    let spans = vec![
        Span::styled(
            " SHAZTUI ",
            Style::default()
                .fg(Color::Black)
                .bg(ACCENT)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        badge(app.source.badge(), source_color),
        Span::raw(" "),
        badge(&format!("WARP:{}", app.warp.label()), ACCENT_DIM),
        Span::raw(" "),
        badge(listen_text, listen_color),
        Span::raw("  "),
        Span::styled("DB ", Style::default().fg(MUTED)),
        Span::styled(
            format!("{} tracks", app.track_count),
            Style::default().fg(YELLOW).add_modifier(Modifier::BOLD),
        ),
    ];
    let line = Line::from(spans);
    frame.render_widget(Paragraph::new(line), inner);
}

fn level_color(value: f32) -> Color {
    if value > 0.78 {
        MAGENTA
    } else if value > 0.5 {
        YELLOW
    } else if value > 0.24 {
        ACCENT
    } else {
        ACCENT_DIM
    }
}

fn draw_signal(frame: &mut Frame, area: Rect, app: &App) {
    let outer = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(ACCENT_DIM))
        .title(Span::styled(
            " SIGNAL ",
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ));
    let inner = outer.inner(area);
    frame.render_widget(outer, area);

    let rows = Layout::vertical([
        Constraint::Percentage(38),
        Constraint::Percentage(42),
        Constraint::Length(3),
    ])
    .split(inner);

    draw_spectrum(frame, rows[0], app);
    draw_constellation(frame, rows[1], app);
    draw_vu(frame, rows[2], app);
}

fn draw_spectrum(frame: &mut Frame, area: Rect, app: &App) {
    let canvas = Canvas::default()
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(ACCENT_DIM))
                .title(Span::styled(
                    " SPECTRUM · 64 BANDS ",
                    Style::default().fg(MUTED),
                )),
        )
        .marker(Marker::Braille)
        .x_bounds([0.0, 64.0])
        .y_bounds([0.0, 1.0])
        .paint(|ctx| {
            for (i, value) in app.spectrum.iter().enumerate() {
                let v = (*value as f64).clamp(0.0, 1.0);
                ctx.draw(&CanvasLine {
                    x1: i as f64 + 0.5,
                    y1: 0.0,
                    x2: i as f64 + 0.5,
                    y2: v,
                    color: level_color(*value),
                });
            }
        });
    frame.render_widget(canvas, area);
}

fn draw_constellation(frame: &mut Frame, area: Rect, app: &App) {
    let duration = 4.0f64;
    let max_freq = 5500.0f64;
    let canvas = Canvas::default()
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(ACCENT_DIM))
                .title(Span::styled(
                    " CONSTELLATION · ✦ PEAKS ",
                    Style::default().fg(MUTED),
                )),
        )
        .marker(Marker::Braille)
        .x_bounds([0.0, duration])
        .y_bounds([0.0, max_freq])
        .paint(|ctx| {
            let coords: Vec<(f64, f64)> = app
                .peaks
                .iter()
                .map(|peak| {
                    let t = peak.frame as f64 * HOP_SIZE as f64 / SAMPLE_RATE as f64;
                    (t.min(duration), peak.freq_hz as f64)
                })
                .collect();
            ctx.draw(&Points {
                coords: &coords,
                color: ACCENT,
            });

            let mut top: Vec<&crate::dsp::Peak> = app.peaks.iter().collect();
            top.sort_by(|a, b| {
                b.magnitude
                    .partial_cmp(&a.magnitude)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            for peak in top.iter().take(48) {
                let t = (peak.frame as f64 * HOP_SIZE as f64 / SAMPLE_RATE as f64).min(duration);
                ctx.print(
                    t,
                    peak.freq_hz as f64,
                    Line::from(Span::styled(
                        "✦",
                        Style::default().fg(YELLOW).add_modifier(Modifier::BOLD),
                    )),
                );
            }
        });
    frame.render_widget(canvas, area);
}

fn draw_vu(frame: &mut Frame, area: Rect, app: &App) {
    let ratio = app.vu.clamp(0.0, 1.0) as f64;
    let color = if ratio > 0.85 {
        RED
    } else if ratio > 0.6 {
        YELLOW
    } else {
        GREEN
    };
    let gauge = Gauge::default()
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(ACCENT_DIM))
                .title(Span::styled(" INPUT VU ", Style::default().fg(MUTED))),
        )
        .gauge_style(Style::default().fg(color).bg(PANEL))
        .ratio(ratio)
        .label(format!("{:.0}%", ratio * 100.0));
    frame.render_widget(gauge, area);
}

fn tabs_line(app: &App) -> Line<'static> {
    let mut spans = Vec::new();
    for pane in [FocusPane::Details, FocusPane::History, FocusPane::Lyrics] {
        let active = app.focus == pane;
        let style = if active {
            Style::default()
                .fg(Color::Black)
                .bg(ACCENT)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(MUTED)
        };
        spans.push(Span::styled(format!(" {} ", pane.label()), style));
        spans.push(Span::raw(" "));
    }
    Line::from(spans)
}

fn draw_right(frame: &mut Frame, area: Rect, app: &App) {
    let border_color = if app.matching { YELLOW } else { ACCENT_DIM };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border_color))
        .title(tabs_line(app));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    match app.focus {
        FocusPane::Details => draw_details(frame, inner, app),
        FocusPane::History => draw_history(frame, inner, app),
        FocusPane::Lyrics => draw_lyrics(frame, inner, app),
    }
}

fn label_span(label: &str) -> Span<'static> {
    Span::styled(
        format!("{label:<12}"),
        Style::default().fg(MUTED).add_modifier(Modifier::BOLD),
    )
}

fn value_span(value: impl Into<String>) -> Span<'static> {
    Span::styled(value.into(), Style::default().fg(Color::White))
}

fn details_lines(details: &MatchDetails) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    lines.push(Line::from(vec![
        label_span("Title"),
        Span::styled(
            details.title.clone(),
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ),
    ]));
    lines.push(Line::from(vec![
        label_span("Artist"),
        value_span(details.artist.clone()),
    ]));
    lines.push(Line::from(vec![
        label_span("Album"),
        value_span(details.album.clone().unwrap_or_else(|| "—".to_string())),
    ]));
    lines.push(Line::from(vec![
        label_span("Year / ISRC"),
        value_span(format!(
            "{}  {}",
            details.year.clone().unwrap_or_else(|| "—".to_string()),
            details.isrc.clone().unwrap_or_else(|| "—".to_string())
        )),
    ]));
    if let Some(genre) = &details.genre {
        lines.push(Line::from(vec![
            label_span("Genre"),
            value_span(genre.clone()),
        ]));
    }
    if let Some(cover) = &details.cover_url {
        lines.push(Line::from(vec![
            label_span("Cover"),
            Span::styled(cover.clone(), Style::default().fg(ACCENT_DIM)),
        ]));
    }
    lines.push(Line::from(""));

    let pct = (details.confidence * 100.0).clamp(0.0, 100.0);
    let filled = ((details.confidence * 24.0).round() as usize).min(24);
    let bar = format!("{}{}", "█".repeat(filled), "░".repeat(24 - filled));
    lines.push(Line::from(vec![
        label_span("Confidence"),
        Span::styled(
            bar,
            Style::default().fg(if details.confidence > 0.5 {
                GREEN
            } else if details.confidence > 0.15 {
                YELLOW
            } else {
                RED
            }),
        ),
        Span::styled(
            format!("  {pct:.1}%"),
            Style::default().fg(Color::White).add_modifier(Modifier::BOLD),
        ),
    ]));
    lines.push(Line::from(vec![
        label_span("Source"),
        Span::styled(
            details.source.clone(),
            Style::default().fg(MAGENTA).add_modifier(Modifier::BOLD),
        ),
    ]));
    lines.push(Line::from(vec![
        label_span("Offset Δ"),
        value_span(format!(
            "{} frames ({:+.2} s)",
            details.offset_frames, details.offset_secs
        )),
    ]));
    lines.push(Line::from(vec![
        label_span("Warp"),
        value_span(details.warp_label.clone()),
    ]));
    lines.push(Line::from(vec![
        label_span("Coherence"),
        value_span(format!(
            "{} / {} hashes",
            details.matched_hashes, details.query_hashes
        )),
    ]));
    lines.push(Line::from(vec![
        label_span("Matched at"),
        value_span(pretty_time(&details.matched_at)),
    ]));
    lines
}

fn draw_details(frame: &mut Frame, area: Rect, app: &App) {
    let content = if let Some(details) = &app.details {
        Text::from(details_lines(details))
    } else {
        Text::from(vec![
            Line::from(""),
            Line::from(Span::styled(
                "No match yet.",
                Style::default().fg(MUTED).add_modifier(Modifier::BOLD),
            )),
            Line::from(""),
            Line::from(vec![
                Span::styled("  SPACE ", Style::default().fg(ACCENT)),
                Span::raw("start continuous listening"),
            ]),
            Line::from(vec![
                Span::styled("  ENTER ", Style::default().fg(ACCENT)),
                Span::raw("identify the last 5 seconds now"),
            ]),
            Line::from(vec![
                Span::styled("  s / w ", Style::default().fg(ACCENT)),
                Span::raw("switch input source / warp probes"),
            ]),
        ])
    };
    let paragraph = Paragraph::new(content)
        .wrap(Wrap { trim: false })
        .block(
            Block::default()
                .borders(Borders::NONE)
                .style(Style::default().fg(Color::White)),
        );
    frame.render_widget(paragraph, area);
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
                "History is empty. Matches are persisted to SQLite automatically.",
                Style::default().fg(MUTED),
            )),
        ]))
        .wrap(Wrap { trim: true });
        frame.render_widget(hint, area);
        return;
    }
    let visible = area.height.saturating_sub(1).max(1) as usize;
    let offset = app.history_scroll.min(app.history.len().saturating_sub(1));
    let items: Vec<ListItem> = app
        .history
        .iter()
        .skip(offset)
        .take(visible)
        .map(|entry| {
            let first = Line::from(vec![
                Span::styled(
                    format!("{} #{}  ", pretty_time(&entry.matched_at), entry.id),
                    Style::default().fg(MUTED),
                ),
                Span::styled(
                    format!("{} — {}", entry.title, entry.artist),
                    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
                ),
            ]);
            let second = Line::from(vec![
                Span::raw("            "),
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
    let list = List::new(items);
    frame.render_widget(list, area);
}

fn draw_lyrics(frame: &mut Frame, area: Rect, app: &App) {
    let Some(lyrics) = &app.lyrics else {
        let hint = Paragraph::new(Text::from(vec![
            Line::from(""),
            Line::from(Span::styled(
                "No lyrics yet. LRCLIB results appear after a successful match.",
                Style::default().fg(MUTED),
            )),
        ]))
        .wrap(Wrap { trim: true });
        frame.render_widget(hint, area);
        return;
    };
    let mut lines: Vec<Line> = Vec::with_capacity(lyrics.lines.len() + 1);
    lines.push(Line::from(Span::styled(
        if lyrics.synced {
            "SYNCED LYRICS"
        } else {
            "LYRICS"
        },
        Style::default().fg(MAGENTA).add_modifier(Modifier::BOLD),
    )));
    lines.push(Line::from(""));
    // Fall back to the plain body when the provider returned no parsed lines.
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
    for (timestamp, text) in rows {
        let prefix = timestamp
            .map(|t| {
                let mins = (t / 60.0).floor() as u64;
                let secs = t - mins as f64 * 60.0;
                format!("[{mins:02}:{secs:05.2}] ")
            })
            .unwrap_or_default();
        if prefix.is_empty() {
            lines.push(Line::from(text));
        } else {
            lines.push(Line::from(vec![
                Span::styled(prefix, Style::default().fg(ACCENT_DIM)),
                Span::raw(text),
            ]));
        }
    }
    let paragraph = Paragraph::new(Text::from(lines))
        .scroll((app.lyrics_scroll as u16, 0))
        .wrap(Wrap { trim: false });
    frame.render_widget(paragraph, area);
}

fn draw_footer(frame: &mut Frame, area: Rect, app: &App) {
    let status = if let Some((message, _)) = &app.toast {
        message.clone()
    } else {
        app.status.clone()
    };
    let status_color = if app.toast.is_some() {
        YELLOW
    } else if app.matching {
        MAGENTA
    } else {
        ACCENT
    };
    let keys = Line::from(vec![
        Span::styled("SPACE", Style::default().fg(ACCENT)),
        Span::styled(" listen  ", Style::default().fg(MUTED)),
        Span::styled("ENTER", Style::default().fg(ACCENT)),
        Span::styled(" burst  ", Style::default().fg(MUTED)),
        Span::styled("s", Style::default().fg(ACCENT)),
        Span::styled(" source  ", Style::default().fg(MUTED)),
        Span::styled("w", Style::default().fg(ACCENT)),
        Span::styled(" warp  ", Style::default().fg(MUTED)),
        Span::styled("j/k", Style::default().fg(ACCENT)),
        Span::styled(" scroll  ", Style::default().fg(MUTED)),
        Span::styled("l/;", Style::default().fg(ACCENT)),
        Span::styled(" pane  ", Style::default().fg(MUTED)),
        Span::styled("y", Style::default().fg(ACCENT)),
        Span::styled(" yank  ", Style::default().fg(MUTED)),
        Span::styled("x", Style::default().fg(ACCENT)),
        Span::styled(" hook  ", Style::default().fg(MUTED)),
        Span::styled("i", Style::default().fg(ACCENT)),
        Span::styled(" index  ", Style::default().fg(MUTED)),
        Span::styled("q", Style::default().fg(ACCENT)),
        Span::styled(" quit", Style::default().fg(MUTED)),
    ]);
    let text = Text::from(vec![
        Line::from(vec![
            Span::styled("◆ ", Style::default().fg(status_color)),
            Span::styled(status, Style::default().fg(status_color)),
        ]),
        keys,
    ]);
    let paragraph = Paragraph::new(text).style(Style::default().bg(PANEL));
    frame.render_widget(paragraph, area);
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
    let rect = centered_rect(area, 76, 5);
    frame.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(ACCENT))
        .title(Span::styled(
            " INDEX LOCAL MUSIC DIRECTORY ",
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ))
        .style(Style::default().bg(PANEL));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    let hint = Line::from(vec![
        Span::styled("> ", Style::default().fg(MAGENTA)),
        Span::styled(input.to_string(), Style::default().fg(Color::White)),
        Span::styled("▏", Style::default().fg(ACCENT)),
    ]);
    let text = Text::from(vec![
        hint,
        Line::from(Span::styled(
            "Enter to index · Esc to cancel",
            Style::default().fg(MUTED),
        )),
    ]);
    frame.render_widget(Paragraph::new(text).wrap(Wrap { trim: false }), inner);
}

fn draw_progress(frame: &mut Frame, area: Rect, done: usize, total: usize, current: &str) {
    let rect = Rect::new(
        area.x + area.width.saturating_sub(area.width.min(72)) / 2,
        area.y + area.height.saturating_sub(4),
        area.width.min(72),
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
                .border_style(Style::default().fg(YELLOW))
                .title(Span::styled(
                    " INDEXING ",
                    Style::default().fg(YELLOW).add_modifier(Modifier::BOLD),
                )),
        )
        .gauge_style(Style::default().fg(YELLOW).bg(PANEL))
        .ratio(ratio)
        .label(label);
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

/// Keeps clippy quiet about unused imports on some feature combinations.
#[allow(dead_code)]
fn _alignment_marker() -> Alignment {
    Alignment::Center
}
