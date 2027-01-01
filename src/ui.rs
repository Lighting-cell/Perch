use crate::app::{App, Focus, Selection};
use crate::metrics::{format_reset, format_tokens, AccountQuota};
use crate::pty::Runtime;
use crate::session::{AgentKind, Session, SessionState};
use crate::term;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph};
use ratatui::Frame;
use std::time::{Duration, SystemTime};

const LIST_WIDTH: u16 = 48;
const ACCOUNT_HEIGHT: u16 = 1;
const STATUS_HEIGHT: u16 = 1;
const WORKSPACE_HEIGHT: u16 = 3;
const RIPPLE: [&str; 8] = ["·", "∘", "○", "◎", "◉", "◎", "○", "∘"];
#[derive(Clone, Copy)]
struct Theme {
    text_secondary: Color,
    text_muted: Color,
    border_idle: Color,
    accent_cyan: Color,
    accent_green: Color,
    accent_yellow: Color,
    accent_red: Color,
    status_bg: Color,
    status_fg: Color,
    popup_bg: Color,
    popup_fg: Color,
    highlight_bg: Color,
    highlight_fg: Color,
    search_bg: Color,
    search_fg: Color,
    accent_ink: Color,
}

fn theme(kind: crate::config::ThemeKind) -> Theme {
    use crate::config::ThemeKind;
    match kind {
        ThemeKind::Dark => Theme {
            text_secondary: Color::Rgb(176, 186, 198),
            text_muted: Color::Rgb(132, 146, 160),
            border_idle: Color::Rgb(86, 108, 130),
            accent_cyan: Color::Rgb(120, 220, 255),
            accent_green: Color::Rgb(120, 235, 150),
            accent_yellow: Color::Rgb(255, 220, 100),
            accent_red: Color::Rgb(255, 110, 110),
            status_bg: Color::DarkGray,
            status_fg: Color::White,
            popup_bg: Color::Black,
            popup_fg: Color::White,
            highlight_bg: Color::DarkGray,
            highlight_fg: Color::White,
            search_bg: Color::Rgb(95, 75, 0),
            search_fg: Color::Rgb(255, 240, 180),
            accent_ink: Color::Black,
        },
        ThemeKind::HighContrast => Theme {
            text_secondary: Color::Rgb(240, 244, 248),
            text_muted: Color::Rgb(200, 208, 216),
            border_idle: Color::Rgb(170, 184, 198),
            accent_cyan: Color::Rgb(0, 255, 255),
            accent_green: Color::Rgb(80, 255, 140),
            accent_yellow: Color::Rgb(255, 255, 0),
            accent_red: Color::Rgb(255, 90, 90),
            status_bg: Color::Black,
            status_fg: Color::White,
            popup_bg: Color::Black,
            popup_fg: Color::White,
            highlight_bg: Color::Rgb(40, 80, 110),
            highlight_fg: Color::White,
            search_bg: Color::Rgb(90, 70, 0),
            search_fg: Color::Yellow,
            accent_ink: Color::Black,
        },
        ThemeKind::Light => Theme {
            text_secondary: Color::Rgb(60, 72, 84),
            text_muted: Color::Rgb(95, 108, 120),
            border_idle: Color::Rgb(125, 138, 150),
            accent_cyan: Color::Rgb(0, 100, 180),
            accent_green: Color::Rgb(0, 130, 60),
            accent_yellow: Color::Rgb(168, 105, 0),
            accent_red: Color::Rgb(190, 30, 30),
            status_bg: Color::Rgb(220, 226, 232),
            status_fg: Color::Rgb(20, 24, 28),
            popup_bg: Color::Rgb(248, 249, 250),
            popup_fg: Color::Rgb(20, 24, 28),
            highlight_bg: Color::Rgb(200, 220, 240),
            highlight_fg: Color::Rgb(10, 30, 60),
            search_bg: Color::Rgb(255, 236, 160),
            search_fg: Color::Rgb(20, 24, 28),
            accent_ink: Color::Black,
        },
    }
}

fn column_rects(total: Rect) -> Option<(Rect, Rect)> {
    let account_height = total.height.min(ACCOUNT_HEIGHT);
    let status_height = total.height.min(STATUS_HEIGHT);
    let main_height = total.height.saturating_sub(account_height + status_height);
    if main_height < 3 || total.width < 4 {
        return None;
    }
    let main = Rect::new(total.x, total.y + account_height, total.width, main_height);
    let columns = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(LIST_WIDTH), Constraint::Min(20)])
        .split(main);
    if columns.len() < 2 || columns[1].width == 0 {
        return None;
    }
    Some((columns[0], columns[1]))
}

fn left_column(total: Rect) -> Option<Rect> {
    column_rects(total).map(|(left, _)| left)
}

fn right_column(total: Rect) -> Option<Rect> {
    column_rects(total).map(|(_, right)| right)
}

fn split_left(area: Rect) -> (Rect, Rect) {
    if area.height <= WORKSPACE_HEIGHT + 5 {
        return (area, Rect::new(area.x, area.y + area.height, area.width, 0));
    }
    let workspace_height = ((area.height as u32 * 45 / 100) as u16)
        .max(WORKSPACE_HEIGHT + 2)
        .min(area.height - 4);
    let list = Rect::new(area.x, area.y, area.width, area.height - workspace_height);
    let workspace = Rect::new(area.x, area.y + list.height, area.width, workspace_height);
    (list, workspace)
}

pub fn list_contains(total: Rect, column: u16, row: u16) -> bool {
    let Some(left) = left_column(total) else {
        return false;
    };
    let (list, _) = split_left(left);
    column > list.x
        && column + 2 < list.x + list.width
        && row > list.y
        && row + 1 < list.y + list.height
}

pub fn terminal_area(total: Rect) -> Rect {
    let Some(right) = right_column(total) else {
        return Rect::new(0, 0, 0, 0);
    };
    Block::default().borders(Borders::ALL).inner(right)
}

pub fn workspace_area(total: Rect) -> Rect {
    let Some(left) = left_column(total) else {
        return Rect::new(0, 0, 0, 0);
    };
    split_left(left).1
}

pub fn draw(frame: &mut Frame, app: &App, rt: &Runtime) {
    draw_frame(frame, app, rt, false);
}

pub fn draw_native(frame: &mut Frame, app: &App, rt: &Runtime) {
    draw_frame(frame, app, rt, true);
}

fn set_frame_cursor(frame: &mut Frame, app: &App, position: (u16, u16)) {
    app.frame_cursor.set(Some(position));
    frame.set_cursor_position(position);
}

fn draw_frame(frame: &mut Frame, app: &App, rt: &Runtime, native: bool) {
    app.list_rail.set(None);
    app.workspace_rail.set(None);
    app.ime_anchor.set(None);
    app.frame_cursor.set(None);
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return;
    }
    let account_height = area.height.min(ACCOUNT_HEIGHT);
    let status_height = area.height.min(STATUS_HEIGHT);
    let main_height = area.height.saturating_sub(account_height + status_height);
    let accounts = Rect::new(area.x, area.y, area.width, account_height);
    let main = Rect::new(area.x, area.y + account_height, area.width, main_height);
    let status = Rect::new(
        area.x,
        area.y + account_height + main_height,
        area.width,
        status_height,
    );

    if accounts.height > 0 {
        draw_accounts(frame, app, accounts);
    }
    if main.height > 0 {
        if let Some((left, right)) = column_rects(area) {
            let (list_area, workspace) = split_left(left);
            draw_list(frame, app, list_area);
            draw_workspace(frame, app, workspace);
            draw_terminal(frame, app, rt, right, native);
        }
    }
    if status.height > 0 {
        draw_status(frame, app, rt, status);
    }
    if app.focus == Focus::NewSession {
        draw_new_session(frame, app, area);
    }
    if app.show_stats {
        draw_stats(frame, app, area);
    }
}

fn draw_accounts(frame: &mut Frame, app: &App, area: Rect) {
    let theme = theme(app.config.theme);
    let now = SystemTime::now();
    let Some(session) = app.selected_session() else {
        let placeholder = Paragraph::new(" 账户额度 N/A（无会话）")
            .style(Style::default().bg(theme.status_bg).fg(theme.status_fg));
        frame.render_widget(placeholder, area);
        return;
    };

    let active_agent = session.agent_active && session.agent.is_known();
    let agent_label = if active_agent {
        session.agent.short_label().to_string()
    } else if session.agent.is_known() {
        session.spec.shell.label().to_string()
    } else {
        session
            .metrics
            .provider
            .clone()
            .unwrap_or_else(|| session.spec.shell.label().to_string())
    };
    let mut spans = vec![
        Span::raw(" "),
        Span::styled(
            agent_label.clone(),
            Style::default()
                .fg(theme.accent_cyan)
                .add_modifier(Modifier::BOLD),
        ),
    ];
    if active_agent {
        if let Some(model) = session.metrics.model.as_deref().map(short_model) {
            if !model.is_empty() {
                spans.push(Span::styled(
                    format!(" · {model}"),
                    Style::default().fg(theme.text_secondary),
                ));
            }
        }
    }
    let context_text = if !active_agent {
        format!("  {}", session.effective_cwd().display())
    } else if let Some(context) = session.metrics.context {
        format!(
            "  ctx {:.0}% · {}/{}",
            context.percent(),
            format_tokens(context.used),
            format_tokens(context.limit)
        )
    } else if let Some(limit) = session.metrics.limit() {
        format!("  ctx —/{}", format_tokens(limit))
    } else {
        "  ctx —".to_string()
    };
    spans.push(Span::styled(
        context_text,
        Style::default().fg(theme.status_fg),
    ));

    let mut accounts: Vec<&AccountQuota> = Vec::new();
    if active_agent {
        if let Some(quota) = &session.quota {
            if account_matches_session(quota, session) {
                accounts.push(quota);
            }
        }
        for account in &app.accounts {
            if !account_matches_session(account, session) {
                continue;
            }
            if accounts
                .iter()
                .any(|existing| existing.key() == account.key())
            {
                continue;
            }
            accounts.push(account);
        }
    }
    let mut displayed = 0;
    for account in accounts {
        let active_windows: Vec<_> = account
            .windows
            .iter()
            .filter(|window| window.resets_at.is_none_or(|at| at > now))
            .collect();
        if active_windows.is_empty() && account.balance.is_none() {
            continue;
        }
        spans.push(Span::styled(
            "  |  ",
            Style::default().fg(theme.text_secondary),
        ));
        displayed += 1;
        if !account.label().eq_ignore_ascii_case(&agent_label) {
            spans.push(Span::styled(
                account.label(),
                Style::default()
                    .fg(theme.accent_cyan)
                    .add_modifier(Modifier::BOLD),
            ));
            spans.push(Span::raw(" "));
        }
        if let Some(balance) = &account.balance {
            if balance.unlimited {
                spans.push(Span::styled(
                    "unlimited ",
                    Style::default().fg(theme.accent_green),
                ));
            } else {
                let currency = balance.currency.to_ascii_uppercase();
                let symbol = match currency.as_str() {
                    "USD" => "$",
                    "CNY" | "RMB" => "¥",
                    "EUR" => "€",
                    _ => "",
                };
                let text = if symbol.is_empty() {
                    format!("{:.2} {} left ", balance.remaining, balance.currency)
                } else {
                    format!("{symbol}{:.2} left ", balance.remaining)
                };
                spans.push(Span::styled(text, Style::default().fg(theme.accent_green)));
            }
        }
        for window in active_windows {
            let remaining = window.remaining_percent();
            let color = if remaining >= 50.0 {
                theme.accent_green
            } else if remaining >= 20.0 {
                theme.accent_yellow
            } else {
                theme.accent_red
            };
            spans.push(Span::styled(
                format!("{} {:.0}% left ", window.label, remaining),
                Style::default().fg(color),
            ));
            if let Some(reset) = window.resets_in(now) {
                spans.push(Span::styled(
                    format!("({} reset) ", format_reset(reset)),
                    Style::default().fg(theme.text_secondary),
                ));
            }
        }
    }

    if displayed == 0 {
        spans.push(Span::styled(
            "  |  quota N/A",
            Style::default().fg(theme.text_secondary),
        ));
    }

    let line = Paragraph::new(Line::from(spans))
        .style(Style::default().bg(theme.status_bg).fg(theme.status_fg));
    frame.render_widget(line, area);
}

fn account_matches_session(account: &AccountQuota, session: &Session) -> bool {
    let provider = account.provider.to_ascii_lowercase();
    let agent = session.agent.label().to_ascii_lowercase();
    let api = session
        .metrics
        .api_provider
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    let model = session
        .metrics
        .model
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    let generic = session
        .metrics
        .provider
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();

    if provider.contains("codex") {
        return matches!(session.agent, AgentKind::Codex);
    }
    if provider.contains("qoder") {
        return matches!(session.agent, AgentKind::Qoder);
    }
    if provider.contains("claude") || provider.contains("anthropic") {
        return matches!(session.agent, AgentKind::ClaudeCode);
    }
    if provider.contains("deepseek") {
        return !matches!(session.agent, AgentKind::Qoder)
            && (api.contains("deepseek")
                || model.contains("deepseek")
                || generic.contains("deepseek"));
    }
    if provider.is_empty() {
        return false;
    }
    provider == agent
        || provider == api
        || provider == generic
        || agent.contains(&provider)
        || provider.contains(&agent)
        || (!api.is_empty() && provider.contains(&api))
}

fn draw_scrollbar(
    frame: &mut Frame,
    area: Rect,
    total: usize,
    viewport: usize,
    offset: usize,
    theme: Theme,
) -> Option<(u16, u16)> {
    if area.width == 0 || area.height == 0 || viewport == 0 || total <= viewport {
        return None;
    }
    let viewport = viewport.min(area.height as usize);
    let max_offset = total - viewport;
    let thumb_len = ((viewport * viewport) / total).max(1).min(viewport);
    let thumb_span = viewport - thumb_len;
    let thumb_top = offset.min(max_offset) * thumb_span / max_offset;
    let track_style = Style::default().fg(theme.border_idle);
    let thumb_style = Style::default().fg(theme.accent_cyan);
    let lines: Vec<Line> = (0..viewport)
        .map(|row| {
            if row >= thumb_top && row < thumb_top + thumb_len {
                Line::from(Span::styled("█", thumb_style))
            } else {
                Line::from(Span::styled("│", track_style))
            }
        })
        .collect();
    frame.render_widget(
        Paragraph::new(Text::from(lines)),
        Rect::new(area.x, area.y, 1, viewport as u16),
    );
    Some((
        area.y + thumb_top as u16,
        area.y + (thumb_top + thumb_len) as u16,
    ))
}

fn draw_horizontal_scrollbar(
    frame: &mut Frame,
    area: Rect,
    total: usize,
    viewport: usize,
    offset: usize,
    theme: Theme,
) -> Option<crate::app::HorizontalRail> {
    if area.width == 0 || area.height == 0 || viewport == 0 || total <= viewport {
        return None;
    }
    let width = area.width as usize;
    let max_offset = total - viewport;
    let thumb_len = ((viewport * width) / total).max(1).min(width);
    let thumb_span = width - thumb_len;
    let thumb_left = offset.min(max_offset) * thumb_span / max_offset;
    let mut cells = Vec::with_capacity(width);
    for index in 0..width {
        if index >= thumb_left && index < thumb_left + thumb_len {
            cells.push(Span::styled("━", Style::default().fg(theme.accent_cyan)));
        } else {
            cells.push(Span::styled("─", Style::default().fg(theme.border_idle)));
        }
    }
    frame.render_widget(Paragraph::new(Line::from(cells)), area);
    Some(crate::app::HorizontalRail {
        x: area.x,
        y: area.y,
        width: area.width,
        thumb_width: thumb_len as u16,
        max_offset,
        offset,
    })
}

pub(crate) fn rail_colors(kind: crate::config::ThemeKind) -> (Color, Color) {
    let theme = theme(kind);
    (theme.border_idle, theme.accent_cyan)
}

fn line_display_width(line: &Line<'_>) -> usize {
    line.spans
        .iter()
        .map(|span| display_width_usize(&span.content))
        .sum()
}

fn display_width_usize(text: &str) -> usize {
    unicode_width::UnicodeWidthStr::width(text)
}

fn draw_list(frame: &mut Frame, app: &App, area: Rect) {
    let theme = theme(app.config.theme);
    let focused = app.focus == Focus::List;
    let mut border_style = Style::default().fg(if focused {
        theme.accent_cyan
    } else {
        theme.border_idle
    });
    if focused {
        border_style = border_style.add_modifier(Modifier::BOLD);
    }
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(if focused {
            BorderType::Thick
        } else {
            BorderType::Rounded
        })
        .title(Span::styled(
            " 会话 ",
            Style::default()
                .fg(if focused {
                    theme.accent_cyan
                } else {
                    theme.text_secondary
                })
                .add_modifier(Modifier::BOLD),
        ))
        .border_style(border_style);
    if app.sessions.is_empty() {
        app.list_hit_rows.borrow_mut().clear();
        let placeholder = Paragraph::new("尚无会话\n\n按 n 或 F2 新建")
            .block(block)
            .alignment(Alignment::Center);
        frame.render_widget(placeholder, area);
        return;
    }
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let mut flat: Vec<(Option<usize>, Line<'static>)> = Vec::new();
    let mut projects: Vec<String> = Vec::new();
    for session in &app.sessions {
        let key = App::project_key(session);
        if !projects.contains(&key) {
            projects.push(key);
        }
    }
    for project in projects {
        let group: Vec<(usize, &Session)> = app
            .sessions
            .iter()
            .enumerate()
            .filter(|(_, session)| App::project_key(session) == project)
            .collect();
        let Some((_, first)) = group.first() else {
            continue;
        };
        let collapsed = app.is_project_collapsed(first);
        let count = group.len();
        let icon = if collapsed { "▸" } else { "▾" };
        let label = format!(" {icon} {} ({count})", first.effective_cwd().display());
        flat.push((
            None,
            Line::from(Span::styled(
                label,
                Style::default()
                    .fg(theme.accent_cyan)
                    .add_modifier(Modifier::BOLD),
            )),
        ));
        if collapsed {
            continue;
        }
        for (index, session) in group {
            for line in session_lines(index, session, app.anim_frame, theme) {
                if index == app.selected {
                    let mut spans = vec![Span::styled(
                        "▶ ",
                        Style::default()
                            .fg(theme.accent_cyan)
                            .add_modifier(Modifier::BOLD),
                    )];
                    spans.extend(line.spans.into_iter().map(|span| {
                        Span::styled(
                            span.content,
                            span.style
                                .fg(theme.highlight_fg)
                                .bg(theme.highlight_bg)
                                .add_modifier(Modifier::BOLD),
                        )
                    }));
                    flat.push((
                        Some(index),
                        Line::from(spans).style(Style::default().bg(theme.highlight_bg)),
                    ));
                } else {
                    let mut spans = vec![Span::raw("  ")];
                    spans.extend(line.spans);
                    flat.push((Some(index), Line::from(spans)));
                }
            }
        }
    }
    let total = flat.len();
    let max_width = flat
        .iter()
        .map(|(_, line)| line_display_width(line))
        .max()
        .unwrap_or(0);
    let mut horizontal = max_width > usize::from(inner.width);
    let mut vertical = total > inner.height.saturating_sub(u16::from(horizontal)) as usize;
    let mut content_width = inner.width.saturating_sub(u16::from(vertical));
    horizontal = max_width > usize::from(content_width);
    vertical = total > inner.height.saturating_sub(u16::from(horizontal)) as usize;
    content_width = inner.width.saturating_sub(u16::from(vertical));
    let viewport_height = inner.height.saturating_sub(u16::from(horizontal));
    let viewport = viewport_height as usize;
    let max_scroll_x = max_width.saturating_sub(usize::from(content_width));
    let scroll_x = app.list_scroll_x.get().min(max_scroll_x);
    app.list_scroll_x.set(scroll_x);
    let content_area = Rect::new(inner.x, inner.y, content_width, viewport_height);
    let selected_start = flat
        .iter()
        .position(|(id, _)| *id == Some(app.selected))
        .unwrap_or(0);
    let selected_end = flat
        .iter()
        .rposition(|(id, _)| *id == Some(app.selected))
        .unwrap_or(selected_start);
    let offset = if total > viewport {
        let desired = (selected_end + 1).saturating_sub(viewport);
        desired
            .min(selected_start)
            .min(total.saturating_sub(viewport))
    } else {
        0
    };
    let visible: Vec<Line> = flat
        .iter()
        .skip(offset)
        .take(viewport)
        .map(|(_, line)| line.clone())
        .collect();
    let hit_rows: Vec<(u16, Option<usize>)> = flat
        .iter()
        .skip(offset)
        .take(viewport)
        .enumerate()
        .map(|(row, (id, _))| (inner.y + row as u16, *id))
        .collect();
    *app.list_hit_rows.borrow_mut() = hit_rows;
    frame.render_widget(
        Paragraph::new(Text::from(visible)).scroll((0, scroll_x.min(u16::MAX as usize) as u16)),
        content_area,
    );
    if vertical {
        draw_scrollbar(
            frame,
            Rect::new(inner.x + inner.width - 1, inner.y, 1, viewport_height),
            total,
            viewport,
            offset,
            theme,
        );
    }
    if horizontal {
        app.list_rail.set(draw_horizontal_scrollbar(
            frame,
            Rect::new(inner.x, inner.y + inner.height - 1, content_width, 1),
            max_width,
            usize::from(content_width),
            scroll_x,
            theme,
        ));
    }
}

fn session_lines(
    index: usize,
    session: &Session,
    anim_frame: u8,
    theme: Theme,
) -> Vec<Line<'static>> {
    let state_style = state_style(session.state, theme);
    let mut head = vec![Span::styled(
        format!("{:>2} ", index + 1),
        Style::default().fg(if index < 9 {
            theme.accent_cyan
        } else {
            theme.text_muted
        }),
    )];
    let (indicator, indicator_color) = match session.state {
        SessionState::Running if session.agent.is_known() && session.agent_active => {
            let frame = anim_frame as usize % RIPPLE.len();
            let color = if (3..=4).contains(&frame) {
                theme.accent_green
            } else {
                theme.accent_cyan
            };
            (RIPPLE[frame], color)
        }
        SessionState::Running => ("●", theme.accent_green),
        SessionState::WaitingInput => ("●", theme.accent_yellow),
        SessionState::Idle => ("○", theme.text_secondary),
        SessionState::Completed => ("✓", theme.accent_cyan),
        SessionState::Exited { .. } => ("×", theme.accent_red),
    };
    head.push(Span::styled(
        format!("{indicator:<2} "),
        Style::default().fg(indicator_color),
    ));
    let agent_label = if session.agent.is_known() {
        session.agent.short_label().to_string()
    } else {
        session
            .metrics
            .provider
            .clone()
            .unwrap_or_else(|| session.spec.shell.label().to_string())
    };
    let agent_label = truncate(&agent_label, 8);
    let agent_known = session.agent.is_known() || session.metrics.provider.is_some();
    let agent_color = if agent_known {
        theme.accent_cyan
    } else {
        theme.text_muted
    };
    head.extend([
        Span::styled(
            format!("{:<8}", agent_label),
            Style::default().fg(agent_color),
        ),
        Span::raw(" "),
        Span::styled(format!("{:<8}", session.state.label()), state_style),
        Span::raw(" "),
        Span::styled(
            format_duration(session.duration()),
            Style::default().fg(theme.text_secondary),
        ),
    ]);
    let exit_summary = matches!(
        session.state,
        SessionState::Completed | SessionState::Exited { .. }
    ) && (session.activity.summary.contains("已退出")
        || session.activity.summary.contains("已终止"));
    let base_summary = if let Some(name) = session
        .custom_title
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        name.to_string()
    } else if let Some(name) = session
        .metrics
        .session_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        name.to_string()
    } else if session.activity.summary.is_empty() || exit_summary {
        if session.agent == AgentKind::Unknown || !session.agent_active {
            session.effective_cwd().display().to_string()
        } else {
            format!("[{}] {}", session.spec.shell.label(), session.title)
        }
    } else {
        session.activity.summary.clone()
    };
    let mut summary_text = match session
        .note
        .as_deref()
        .map(str::trim)
        .filter(|note| !note.is_empty())
    {
        Some(note) => format!("{base_summary} · {note}"),
        None => base_summary,
    };
    if session.connection.is_remote() {
        summary_text = format!("[{}] {summary_text}", session.connection.label());
    }
    let summary = Line::from(vec![Span::styled(
        format!("  {}", summary_text),
        Style::default().fg(theme.text_secondary),
    )]);
    let (mut metrics_text, context_color) = if let Some(context) = session.metrics.context {
        let percent = context.percent();
        let color = if percent >= 80.0 {
            theme.accent_red
        } else if percent >= 60.0 {
            theme.accent_yellow
        } else {
            theme.text_secondary
        };
        (
            format!(
                "ctx {:.0}% · {}/{}",
                percent,
                format_tokens(context.used),
                format_tokens(context.limit)
            ),
            color,
        )
    } else if let Some(limit) = session.metrics.limit() {
        (
            format!("ctx —/{}", format_tokens(limit)),
            theme.text_secondary,
        )
    } else {
        ("ctx —".to_string(), theme.text_secondary)
    };
    if let Some(model) = &session.metrics.model {
        let model = short_model(model);
        if !model.is_empty() {
            metrics_text.push_str(" · ");
            metrics_text.push_str(model);
        }
    }
    let mut rows = vec![Line::from(head), summary];
    let show_metrics = session.agent.is_known()
        || session.metrics.context.is_some()
        || session.metrics.limit().is_some()
        || session.metrics.model.is_some();
    if show_metrics {
        rows.push(Line::from(vec![Span::styled(
            format!("  {metrics_text}"),
            Style::default().fg(context_color),
        )]));
    }
    rows
}

fn draw_terminal(frame: &mut Frame, app: &App, rt: &Runtime, area: Rect, native: bool) {
    let theme = theme(app.config.theme);
    let title = match app.selected_session() {
        Some(session) => {
            let active_agent = session.agent_active && session.agent.is_known();
            let agent_title = if active_agent {
                session.agent.label().to_string()
            } else {
                session.spec.shell.label().to_string()
            };
            let mut parts = vec![if session.connection.is_remote() {
                format!("{} · {}", session.connection.label(), agent_title)
            } else {
                agent_title.clone()
            }];
            if active_agent {
                if let Some(api_provider) = &session.metrics.api_provider {
                    if !api_provider.eq_ignore_ascii_case(&agent_title) {
                        parts.push(api_provider.clone());
                    }
                }
                if let Some(model) = &session.metrics.model {
                    let model = short_model(model);
                    if !model.is_empty() {
                        parts.push(model.to_string());
                    }
                }
            }
            parts.push(session.state.label().to_string());
            parts.push(format!(
                "pid {}",
                session
                    .pid
                    .map(|pid| pid.to_string())
                    .unwrap_or_else(|| "?".to_string())
            ));
            if let Some(updated) = session.metrics.updated_at {
                if let Ok(age) = updated.elapsed() {
                    if age > Duration::from_secs(300) {
                        parts.push(format!("updated {} ago", format_reset(age)));
                    }
                }
            }
            format!(" {} ", parts.join(" · "))
        }
        None => " 终端 ".to_string(),
    };
    let focused = app.focus == Focus::Terminal;
    let mut border_style = Style::default().fg(if focused {
        theme.accent_cyan
    } else {
        theme.border_idle
    });
    if focused {
        border_style = border_style.add_modifier(Modifier::BOLD);
    }
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(if focused {
            BorderType::Thick
        } else {
            BorderType::Rounded
        })
        .title(Span::styled(
            title,
            Style::default()
                .fg(if focused {
                    theme.accent_cyan
                } else {
                    theme.text_secondary
                })
                .add_modifier(Modifier::BOLD),
        ))
        .border_style(border_style);
    let inner = block.inner(area);

    if app.selected_session().is_none() {
        let placeholder = Paragraph::new("按 n 或 F2 新建会话")
            .block(block)
            .alignment(Alignment::Center);
        frame.render_widget(placeholder, area);
        return;
    }

    frame.render_widget(block, area);
    let Some(session) = app.selected_session() else {
        return;
    };
    let Some(handle) = rt.term(session.id) else {
        let placeholder = Paragraph::new("会话已退出，按 x 清理").alignment(Alignment::Center);
        frame.render_widget(placeholder, inner);
        return;
    };
    frame.render_widget(Clear, inner);
    let selection = app
        .selection
        .filter(|selection| selection.session == session.id);
    let search = app.search_matches(session.id);
    let (lines, cursor, cursor_visible, at_bottom) = {
        let Ok(parser) = handle.lock() else {
            return;
        };
        let screen = parser.screen();
        let lines = if native && selection.is_none() && search.is_none() {
            draw_terminal_grid(frame.buffer_mut(), inner, screen);
            None
        } else {
            Some(screen_lines(
                screen,
                inner.width,
                inner.height,
                selection,
                search,
                theme,
            ))
        };
        (
            lines,
            screen.cursor_position(),
            screen.cursor_visible() && screen.scrollback() == 0,
            screen.scrollback() == 0,
        )
    };
    if let Some(lines) = lines {
        frame.render_widget(Paragraph::new(Text::from(lines)), inner);
    }
    if app.focus == Focus::Terminal
        && app.search.is_none()
        && app.edit.is_none()
        && !app.show_stats
        && cursor.0 < inner.height
        && cursor.1 < inner.width
    {
        // A running Agent redraws its TUI cursor while it is producing output.
        // That cursor is not a stable text-input position. Keep the last stable
        // anchor until the Agent returns to WaitingInput instead of moving the
        // Windows IME candidate on every output frame.
        let agent_running = session.agent_active && session.state == SessionState::Running;
        if at_bottom && !agent_running {
            let anchor = (inner.x + cursor.1, inner.y + cursor.0);
            app.ime_anchor.set(Some(anchor));
            if cursor_visible {
                set_frame_cursor(frame, app, anchor);
            }
        }
    }
}

fn draw_terminal_grid(
    buffer: &mut ratatui::buffer::Buffer,
    area: Rect,
    screen: &crate::vt::Screen,
) {
    for row in 0..area.height {
        let Some(cells) = screen.visible_cells(row) else {
            break;
        };
        for (col, cell) in cells.iter().take(usize::from(area.width)).enumerate() {
            let style = term::style_for_cell(cell);
            let target = &mut buffer[(area.x + col as u16, area.y + row)];
            target.set_style(style);
            if cell.is_wide_continuation() {
                target.set_skip(true);
            } else if cell.has_contents() && (!cell.is_wide() || col + 1 < usize::from(area.width))
            {
                target.set_symbol(cell.contents());
            }
        }
    }
}

fn draw_workspace(frame: &mut Frame, app: &App, area: Rect) {
    app.workspace_scrollbar.set(None);
    app.workspace_content_bounds.set(None);
    if area.width < 4 || area.height < 2 {
        app.workspace_hit_rows.borrow_mut().clear();
        app.workspace_page_rows.set(0);
        return;
    }
    let theme = theme(app.config.theme);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(theme.border_idle))
        .title(Span::styled(
            " 工作区 ",
            Style::default()
                .fg(theme.accent_cyan)
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    app.workspace_hit_rows.borrow_mut().clear();
    if inner.width == 0 || inner.height == 0 {
        app.workspace_page_rows.set(0);
        return;
    }

    let path_style = Style::default()
        .fg(theme.accent_cyan)
        .add_modifier(Modifier::BOLD);
    let path = app.workspace.current.display().to_string();
    let path_line = Line::from(vec![
        Span::styled(
            " ▸ ",
            Style::default()
                .fg(theme.accent_cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(path.clone(), path_style),
    ]);
    let path_area = Rect::new(inner.x, inner.y, inner.width, 1);

    let list_area = Rect::new(
        inner.x,
        inner.y + 1,
        inner.width,
        inner.height.saturating_sub(1),
    );
    if list_area.height == 0 {
        frame.render_widget(Paragraph::new(path_line), path_area);
        app.workspace_page_rows.set(0);
        return;
    }
    let total = app.workspace.items.len();
    let max_width = app
        .workspace
        .items
        .iter()
        .map(|item| {
            let hint = if item.parent {
                display_width_usize("  返回上级")
            } else {
                0
            };
            display_width_usize(&item.name) + 4 + hint
        })
        .max()
        .unwrap_or(0)
        .max(display_width_usize(&path) + 3);
    let mut horizontal = max_width > usize::from(list_area.width);
    let mut vertical = total > list_area.height.saturating_sub(u16::from(horizontal)) as usize;
    let mut content_width = list_area.width.saturating_sub(u16::from(vertical));
    horizontal = max_width > usize::from(content_width);
    vertical = total > list_area.height.saturating_sub(u16::from(horizontal)) as usize;
    content_width = list_area.width.saturating_sub(u16::from(vertical));
    let content_height = list_area.height.saturating_sub(u16::from(horizontal));
    let rows = content_height as usize;
    app.workspace_page_rows.set(rows);
    let max_scroll = total.saturating_sub(rows);
    let scroll = app.workspace_scroll.get().min(max_scroll);
    if scroll != app.workspace_scroll.get() {
        app.workspace_scroll.set(scroll);
    }
    let max_scroll_x = max_width.saturating_sub(usize::from(content_width));
    let scroll_x = app.workspace_scroll_x.get().min(max_scroll_x);
    app.workspace_scroll_x.set(scroll_x);
    frame.render_widget(
        Paragraph::new(path_line).scroll((0, scroll_x.min(u16::MAX as usize) as u16)),
        path_area,
    );
    if horizontal {
        app.workspace_rail.set(draw_horizontal_scrollbar(
            frame,
            Rect::new(list_area.x, list_area.bottom() - 1, content_width, 1),
            max_width,
            usize::from(content_width),
            scroll_x,
            theme,
        ));
    }

    if total == 0 {
        let empty = Paragraph::new(Line::from(Span::styled(
            "  空目录",
            Style::default().fg(theme.text_muted),
        )))
        .scroll((0, scroll_x.min(u16::MAX as usize) as u16));
        let content_area = Rect::new(list_area.x, list_area.y, content_width, content_height);
        app.workspace_content_bounds
            .set(Some((content_area.x, content_area.x + content_area.width)));
        frame.render_widget(empty, content_area);
        return;
    }

    let content_area = Rect::new(list_area.x, list_area.y, content_width, content_height);
    app.workspace_content_bounds
        .set(Some((content_area.x, content_area.x + content_area.width)));
    let mut lines = Vec::with_capacity(rows);
    let mut hits = app.workspace_hit_rows.borrow_mut();
    for visible in 0..rows {
        let index = scroll + visible;
        let Some(item) = app.workspace.items.get(index) else {
            break;
        };
        let row = list_area.y + visible as u16;
        hits.push((row, Some(index)));
        let selected = app.workspace_selected.as_deref() == Some(item.path.as_path());
        let (icon, icon_color, name_color) = if item.parent {
            ("↑ ", theme.accent_yellow, theme.text_secondary)
        } else if item.is_dir {
            ("▸ ", theme.accent_cyan, theme.accent_cyan)
        } else {
            ("· ", theme.text_muted, theme.status_fg)
        };
        let shown_name = item.name.clone();
        let (icon_style, name_style, hint_style) = if selected {
            let base = Style::default()
                .bg(theme.highlight_bg)
                .fg(theme.highlight_fg)
                .add_modifier(Modifier::BOLD);
            (base, base, base.fg(theme.accent_cyan))
        } else {
            (
                Style::default().fg(icon_color).add_modifier(Modifier::BOLD),
                Style::default().fg(name_color),
                Style::default().fg(theme.text_muted),
            )
        };
        let mut spans = vec![
            Span::styled(format!(" {icon}"), icon_style),
            Span::styled(shown_name, name_style),
        ];
        if item.parent {
            spans.push(Span::styled("  返回上级", hint_style));
        }
        let line = if selected {
            let line_width: usize = spans
                .iter()
                .map(|span| display_width_usize(&span.content))
                .sum();
            let pad = usize::from(content_width).saturating_sub(line_width);
            if pad > 0 {
                spans.push(Span::styled(
                    " ".repeat(pad),
                    Style::default().bg(theme.highlight_bg),
                ));
            }
            Line::from(spans).style(Style::default().bg(theme.highlight_bg))
        } else {
            Line::from(spans)
        };
        lines.push(line);
    }
    drop(hits);
    frame.render_widget(
        Paragraph::new(Text::from(lines)).scroll((0, scroll_x.min(u16::MAX as usize) as u16)),
        content_area,
    );
    if vertical {
        let bar_x = list_area.x + list_area.width - 1;
        if let Some((top, bottom)) = draw_scrollbar(
            frame,
            Rect::new(bar_x, list_area.y, 1, content_height),
            total,
            rows,
            scroll,
            theme,
        ) {
            app.workspace_scrollbar.set(Some((bar_x, top, bottom)));
        }
    }
}

fn screen_lines(
    screen: &crate::vt::Screen,
    width: u16,
    height: u16,
    selection: Option<Selection>,
    search: Option<(&[crate::app::SearchMatch], usize)>,
    theme: Theme,
) -> Vec<Line<'static>> {
    let (rows, cols) = screen.size();
    let rows = rows.get().min(height);
    let cols = cols.get().min(width);
    let top_line = screen.scrollback_len().saturating_sub(screen.scrollback());
    let width = cols.max(1) as usize;
    let visible_matches: Vec<(usize, usize, usize, usize, bool)> = search
        .map(|(matches, current)| {
            matches
                .iter()
                .enumerate()
                .filter_map(|(index, matched)| {
                    let start_row = matched.line + matched.start / width;
                    let end_row = matched.line + matched.end / width;
                    if start_row >= top_line + rows as usize || end_row < top_line {
                        return None;
                    }
                    Some((
                        start_row,
                        end_row,
                        matched.start % width,
                        matched.end % width,
                        index == current,
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    let mut lines = Vec::with_capacity(rows as usize);

    for row in 0..rows {
        let content_line = top_line + row as usize;
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut text = String::new();
        let mut style: Option<Style> = None;
        for col in 0..cols {
            let Some(cell) = screen.cell(row, col) else {
                continue;
            };
            if cell.is_wide_continuation() {
                continue;
            }
            let mut cell_style = term::style_for_cell(cell);
            if selection.is_some_and(|selection| selection.contains(row, col)) {
                cell_style = cell_style.add_modifier(Modifier::REVERSED);
            }
            let col_index = col as usize;
            if let Some((_, _, _, _, is_current)) =
                visible_matches
                    .iter()
                    .find(|(start_row, end_row, start_col, end_col, _)| {
                        content_line >= *start_row
                            && content_line <= *end_row
                            && col_index
                                >= if content_line == *start_row {
                                    *start_col
                                } else {
                                    0
                                }
                            && col_index
                                <= if content_line == *end_row {
                                    *end_col
                                } else {
                                    width - 1
                                }
                    })
            {
                if *is_current {
                    cell_style = cell_style
                        .bg(theme.accent_yellow)
                        .fg(theme.accent_ink)
                        .add_modifier(Modifier::BOLD);
                } else {
                    cell_style = cell_style.bg(theme.search_bg).fg(theme.search_fg);
                }
            }
            if style != Some(cell_style) {
                if let Some(previous) = style.take() {
                    spans.push(Span::styled(std::mem::take(&mut text), previous));
                }
                style = Some(cell_style);
            }
            if cell.has_contents() {
                text.push_str(cell.contents());
            } else {
                text.push(' ');
            }
        }
        if let Some(previous) = style.take() {
            spans.push(Span::styled(text, previous));
        }
        lines.push(Line::from(spans));
    }

    lines
}

fn draw_status(frame: &mut Frame, app: &App, rt: &Runtime, area: Rect) {
    let theme = theme(app.config.theme);
    if let Some(edit) = &app.edit {
        let label = match edit.kind {
            crate::app::EditKind::Rename => "重命名",
            crate::app::EditKind::Note => "备注",
        };
        let prefix = format!(" {label}: ");
        let line = Line::from(Span::styled(
            format!("{prefix}{}  (Enter 保存 · Esc 取消)", edit.buffer),
            Style::default()
                .fg(theme.status_fg)
                .add_modifier(Modifier::BOLD),
        ));
        let paragraph = Paragraph::new(line).style(
            Style::default()
                .bg(theme.highlight_bg)
                .fg(theme.highlight_fg),
        );
        frame.render_widget(paragraph, area);
        let x = (area.x + display_width(&prefix) + display_width(&edit.buffer))
            .min(area.x + area.width.saturating_sub(1));
        set_frame_cursor(frame, app, (x, area.y));
        return;
    }
    if let Some((query, current, total)) = app.search_summary() {
        let prefix = " 查找: ";
        let line = Line::from(Span::styled(
            format!(
                "{prefix}{query}  [{current}/{total}]  Enter 下一个 · Shift+Enter 上一个 · Esc 关闭 "
            ),
            Style::default()
                .fg(theme.accent_ink)
                .add_modifier(Modifier::BOLD),
        ));
        let paragraph = Paragraph::new(line).style(Style::default().bg(theme.accent_cyan));
        frame.render_widget(paragraph, area);
        let x = (area.x + display_width(prefix) + display_width(&query))
            .min(area.x + area.width.saturating_sub(1));
        set_frame_cursor(frame, app, (x, area.y));
        return;
    }
    let hints = match app.focus {
        Focus::List => format!(
            "↑/↓ 选择  Enter 进入  Alt+1..9 快切  {} 新建  {} 删除  {} 清理  {} 折叠  {} 重命名  {} 备注  {} 最近目录  {} Agent 统计  h Shell 历史  {} 退出",
            app.config.key_new_session,
            app.config.key_delete,
            app.config.key_cleanup,
            app.config.key_collapse,
            app.config.key_rename,
            app.config.key_note,
            app.config.key_recent_open,
            app.config.key_stats,
            app.config.key_quit,
        ),
        Focus::Terminal => format!(
            "{} 列表  Alt+1..9 快切  Shift+PgUp/PgDn 回滚  {} 查找  {} 复制全部  F2 新建",
            app.config.key_focus, app.config.key_search, app.config.key_copy_all,
        ),
        Focus::NewSession => "Enter 创建  Tab 切换 shell  ↑/↓ 最近目录  Esc 取消".to_string(),
    };
    let mut spans = vec![Span::raw(format!(" {hints} "))];
    if app.focus == Focus::Terminal {
        if let Some(id) = app.selected_id() {
            let offset = rt.scrollback_offset(id);
            if offset > 0 {
                spans.push(Span::styled(
                    format!(" 回溯 {offset} 行 "),
                    Style::default().fg(theme.accent_yellow),
                ));
            }
        }
    }
    if let Some(notice) = &app.update_notice {
        spans.push(Span::styled(
            format!(" {notice} "),
            Style::default()
                .fg(theme.accent_cyan)
                .add_modifier(Modifier::BOLD),
        ));
    }
    if !app.status.is_empty() {
        spans.push(Span::raw(" "));
        spans.push(Span::styled(
            truncate(&app.status, 80),
            Style::default().fg(theme.accent_yellow),
        ));
    }
    let status = Paragraph::new(Line::from(spans))
        .style(Style::default().bg(theme.status_bg).fg(theme.status_fg));
    frame.render_widget(status, area);
}

fn draw_new_session(frame: &mut Frame, app: &App, area: Rect) {
    let theme = theme(app.config.theme);
    let width = area.width.saturating_sub(10).clamp(24, 76).min(area.width);
    let height = area.height.min(11);
    if width == 0 || height == 0 {
        return;
    }
    let x = area.x + (area.width - width) / 2;
    let y = area.y + (area.height - height) / 2;
    let popup = Rect::new(x, y, width, height);

    frame.render_widget(Clear, popup);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Thick)
        .border_style(
            Style::default()
                .fg(theme.accent_cyan)
                .add_modifier(Modifier::BOLD),
        )
        .title(Span::styled(
            " 新建会话 ",
            Style::default()
                .fg(theme.accent_cyan)
                .add_modifier(Modifier::BOLD),
        ))
        .style(Style::default().bg(theme.popup_bg).fg(theme.popup_fg));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let command = if app.form.command.is_empty() {
        "<留空直接启动交互 shell>".to_string()
    } else {
        app.form.command.clone()
    };
    let cwd_text = truncate(&app.form.cwd().display().to_string(), 48);
    let command_lines = wrap_command_display(&format!("命令: {command}"), inner.width as usize);
    let cursor_lines =
        wrap_command_display(&format!("命令: {}", app.form.command), inner.width as usize);
    let max_command_rows = inner.height.saturating_sub(5).max(1) as usize;
    let start = command_lines.len().saturating_sub(max_command_rows);
    let visible_commands = &command_lines[start..];
    let mut lines = vec![
        Line::from(vec![
            Span::raw("Shell: "),
            Span::styled(
                app.form.shell.label(),
                Style::default()
                    .fg(theme.accent_cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled("   (Tab 切换)", Style::default().fg(theme.text_secondary)),
        ]),
        Line::from(""),
    ];
    for line in visible_commands {
        lines.push(Line::from(Span::styled(
            line.clone(),
            Style::default().fg(theme.popup_fg),
        )));
    }
    lines.push(Line::from(vec![
        Span::raw("目录: "),
        Span::styled(cwd_text, Style::default().fg(theme.popup_fg)),
        Span::styled(
            format!(
                "   ({}/{}, ↑/↓ 切换最近目录)",
                app.form.cwd_index + 1,
                app.form.cwd_options.len()
            ),
            Style::default().fg(theme.text_secondary),
        ),
    ]));
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "Enter 创建 · Esc 取消 · 命令会原样交给 Windows shell",
        Style::default().fg(theme.text_secondary),
    )));
    let paragraph = Paragraph::new(Text::from(lines))
        .style(Style::default().bg(theme.popup_bg).fg(theme.popup_fg));
    frame.render_widget(paragraph, inner);
    if inner.height > 0 && inner.width > 0 {
        let last = cursor_lines.last().map(String::as_str).unwrap_or("");
        let last_width = display_width(last);
        let cursor_line_index = cursor_lines.len().saturating_sub(1);
        let visible_start = if app.form.command.is_empty() {
            command_lines.len().saturating_sub(max_command_rows)
        } else {
            start
        };
        let visible_count = if app.form.command.is_empty() {
            command_lines.len().saturating_sub(visible_start).max(1)
        } else {
            visible_commands.len().max(1)
        };
        let cursor_y = inner.y
            + 2
            + cursor_line_index
                .saturating_sub(visible_start)
                .min(visible_count.saturating_sub(1)) as u16;
        if last_width < inner.width {
            set_frame_cursor(frame, app, (inner.x + last_width, cursor_y));
        } else if cursor_y + 1 < inner.y + inner.height {
            set_frame_cursor(frame, app, (inner.x, cursor_y + 1));
        } else {
            set_frame_cursor(
                frame,
                app,
                (inner.x + inner.width.saturating_sub(1), cursor_y),
            );
        }
    }
}

fn display_width(text: &str) -> u16 {
    text.chars()
        .map(|character| {
            if (character as u32) >= 0x1100 {
                2u16
            } else {
                1u16
            }
        })
        .sum()
}

fn wrap_command_display(text: &str, max_width: usize) -> Vec<String> {
    if max_width == 0 {
        return vec![text.to_string()];
    }
    let mut result = Vec::new();
    let mut current = String::new();
    let mut width = 0usize;
    for character in text.chars() {
        let char_width = if (character as u32) >= 0x1100 { 2 } else { 1 };
        if width + char_width > max_width && !current.is_empty() {
            if let Some(space) = current.rfind(' ') {
                let carry = current[space + 1..].to_string();
                current.truncate(space + 1);
                result.push(std::mem::take(&mut current));
                current = carry;
                width = display_width(&current) as usize;
                if width + char_width > max_width && !current.is_empty() {
                    result.push(std::mem::take(&mut current));
                    width = 0;
                }
            } else {
                result.push(std::mem::take(&mut current));
                width = 0;
            }
        }
        current.push(character);
        width += char_width;
    }
    if !current.is_empty() || result.is_empty() {
        result.push(current);
    }
    result
}

fn wrap_display_width(text: &str, max_width: usize) -> Vec<String> {
    if max_width == 0 {
        return vec![text.to_string()];
    }
    let mut result = Vec::new();
    let mut current = String::new();
    let mut width = 0usize;
    for character in text.chars() {
        let char_width = if (character as u32) >= 0x1100 { 2 } else { 1 };
        if width + char_width > max_width && !current.is_empty() {
            result.push(std::mem::take(&mut current));
            width = 0;
        }
        current.push(character);
        width += char_width;
    }
    if !current.is_empty() || result.is_empty() {
        result.push(current);
    }
    result
}

fn draw_stats(frame: &mut Frame, app: &App, area: Rect) {
    let theme = theme(app.config.theme);
    let width = area.width.saturating_sub(4).clamp(30, 180).min(area.width);
    let height = area.height.saturating_sub(2).clamp(8, 48).min(area.height);
    if width == 0 || height == 0 {
        return;
    }
    let x = area.x + (area.width - width) / 2;
    let y = area.y + (area.height - height) / 2;
    let popup = Rect::new(x, y, width, height);
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Thick)
        .border_style(
            Style::default()
                .fg(theme.accent_cyan)
                .add_modifier(Modifier::BOLD),
        )
        .title(Span::styled(
            if app.show_shell_history {
                " Shell 命令历史 "
            } else {
                " Agent 历史统计 "
            },
            Style::default()
                .fg(theme.accent_cyan)
                .add_modifier(Modifier::BOLD),
        ))
        .style(Style::default().bg(theme.popup_bg).fg(theme.popup_fg));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let head_style = Style::default()
        .fg(theme.accent_cyan)
        .add_modifier(Modifier::BOLD);
    let detail_style = Style::default().fg(theme.popup_fg);
    let muted_style = Style::default().fg(theme.text_secondary);
    let mut raw: Vec<(String, Style)> = Vec::new();
    if !app.show_shell_history {
        let summaries = app.stats.summaries();
        if summaries.is_empty() {
            raw.push((
                " 暂无历史数据：Agent 产生模型/token/上下文/额度后会按时间采样。".to_string(),
                detail_style,
            ));
        } else {
            for summary in &summaries {
                let mut head = format!(" {}", summary.agent);
                if let Some(model) = &summary.model {
                    head.push_str(" · ");
                    head.push_str(short_model(model));
                }
                head.push_str(&format!("   记录 {} 条", summary.samples));
                raw.push((head, head_style));
                let mut detail = String::from("   ");
                match summary.latest_tokens {
                    Some(tokens) => detail.push_str(&format!("tokens {} ", format_tokens(tokens))),
                    None => detail.push_str("tokens — "),
                }
                let has_breakdown = summary.latest_input.is_some()
                    || summary.latest_output.is_some()
                    || summary.latest_cached.is_some();
                if has_breakdown {
                    detail.push_str("(in ");
                    match summary.latest_input {
                        Some(input) => detail.push_str(&format_tokens(input)),
                        None => detail.push('—'),
                    }
                    detail.push_str(" / out ");
                    match summary.latest_output {
                        Some(output) => detail.push_str(&format_tokens(output)),
                        None => detail.push('—'),
                    }
                    detail.push_str(" / cache ");
                    match summary.latest_cached {
                        Some(cached) => detail.push_str(&format_tokens(cached)),
                        None => detail.push('—'),
                    }
                    detail.push_str(") ");
                }
                if let (Some(tokens), Some(peak)) = (summary.latest_tokens, summary.peak_tokens) {
                    if peak > tokens {
                        detail.push_str(&format!("峰值 {} ", format_tokens(peak)));
                    }
                }
                match summary.latest_context {
                    Some(context) => detail.push_str(&format!("ctx {:.0}%  ", context)),
                    None => detail.push_str("ctx —  "),
                }
                match &summary.latest_quota {
                    Some(quota) => detail.push_str(&format!("额度 {}  ", quota)),
                    None => detail.push_str("额度 —  "),
                }
                let age = SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .ok()
                    .map(|now| now.as_secs().saturating_sub(summary.last_at))
                    .unwrap_or(0);
                detail.push_str(&format!("({} ago)", format_reset(Duration::from_secs(age))));
                raw.push((detail, detail_style));
            }
        }
    }
    if app.show_shell_history {
        let commands = app
            .stats
            .commands
            .iter()
            .rev()
            .filter(|command| command.tracked);
        raw.push((
            format!(" 最近 Shell 命令（共 {} 条）", commands.clone().count()),
            head_style,
        ));
        if commands.clone().next().is_none() {
            raw.push((
                "   暂无 Shell 命令记录（在普通 shell 中按 Enter 提交命令后自动记录）".to_string(),
                muted_style,
            ));
        } else {
            for command in commands {
                let age = SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .ok()
                    .map(|now| now.as_secs().saturating_sub(command.at))
                    .unwrap_or(0);
                let name = command
                    .session_name
                    .as_deref()
                    .filter(|name| !name.is_empty())
                    .unwrap_or("shell");
                raw.push((
                    format!(
                        "  {}  {} · {} · {}  {}",
                        format_reset(Duration::from_secs(age)),
                        command.shell,
                        name,
                        command.cwd,
                        command.command
                    ),
                    detail_style,
                ));
            }
        }
    } else {
        raw.push((
            format!(" 最近工具调用（共 {} 条）", app.stats.tools.len()),
            head_style,
        ));
        if app.stats.tools.is_empty() {
            raw.push((
                "   暂无工具调用记录（Codex/Claude/Qoder 等产生工具调用后自动记录）".to_string(),
                muted_style,
            ));
        } else {
            for tool in app.stats.tools.iter().rev() {
                let age = SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .ok()
                    .map(|now| now.as_secs().saturating_sub(tool.at))
                    .unwrap_or(0);
                let mut line = format!(
                    "  {}  {} · {}",
                    format_reset(Duration::from_secs(age)),
                    tool.agent,
                    tool.tool
                );
                if let Some(model) = &tool.model {
                    line.push_str(" (");
                    line.push_str(short_model(model));
                    line.push(')');
                }
                if !tool.detail.is_empty() {
                    line.push_str("  ");
                    line.push_str(&tool.detail);
                }
                raw.push((line, detail_style));
            }
        }
    }
    raw.push((" ↑/↓ PgUp/PgDn 滚动 · Esc 关闭".to_string(), muted_style));

    let max_text_width = width.saturating_sub(4) as usize;
    let mut lines: Vec<Line> = Vec::new();
    for (text, style) in raw {
        let mut split = text.split(['\r', '\n']).peekable();
        while let Some(physical) = split.next() {
            let chunks = wrap_display_width(physical, max_text_width);
            for chunk in chunks {
                lines.push(Line::from(Span::styled(chunk, style)));
            }
            if split.peek().is_some() && physical.is_empty() {
                lines.push(Line::from(Span::styled(String::new(), style)));
            }
        }
    }
    let viewport = inner.height as usize;
    let max_scroll = lines.len().saturating_sub(viewport);
    app.stats_max_scroll.set(max_scroll);
    let scroll = app.stats_scroll.min(max_scroll);
    let visible: Vec<Line> = lines.into_iter().skip(scroll).take(viewport).collect();
    let paragraph = Paragraph::new(Text::from(visible))
        .style(Style::default().bg(theme.popup_bg).fg(theme.popup_fg));
    frame.render_widget(paragraph, inner);
}

fn state_style(state: SessionState, theme: Theme) -> Style {
    let color = match state {
        SessionState::Running => theme.accent_green,
        SessionState::WaitingInput => theme.accent_yellow,
        SessionState::Idle => theme.text_secondary,
        SessionState::Completed => theme.accent_cyan,
        SessionState::Exited { .. } => theme.accent_red,
    };
    Style::default().fg(color)
}

fn format_duration(duration: Duration) -> String {
    let seconds = duration.as_secs();
    if seconds >= 3600 {
        format!(
            "{:02}:{:02}:{:02}",
            seconds / 3600,
            (seconds % 3600) / 60,
            seconds % 60
        )
    } else {
        format!("{:02}:{:02}", seconds / 60, seconds % 60)
    }
}

fn short_model(model: &str) -> &str {
    model.rsplit('/').next().unwrap_or(model)
}

fn truncate(text: &str, max_chars: usize) -> String {
    let mut result: String = text.chars().take(max_chars).collect();
    if text.chars().count() > max_chars {
        result.push('…');
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::metrics::{AccountQuota, ContextUsage, MetricsSource, QuotaWindow};
    use crate::session::{AgentKind, SessionSpec, ShellKind};
    use crate::stats::{StatsEntry, ToolCallEntry};
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    #[test]
    fn native_grid_preserves_wide_cell_background_and_clipping() {
        use std::num::NonZeroU16;
        let mut parser = crate::vt::Parser::new(NonZeroU16::MIN, NonZeroU16::new(5).unwrap(), 10);
        parser.process("a\x1b[41m界b".as_bytes());
        let area = Rect::new(0, 0, 5, 1);
        let mut full = ratatui::buffer::Buffer::empty(area);
        draw_terminal_grid(&mut full, area, parser.screen());
        assert_eq!(full[(1, 0)].symbol(), "界");
        assert!(full[(2, 0)].skip);
        assert_eq!(full[(1, 0)].bg, full[(2, 0)].bg);
        assert_eq!(full[(3, 0)].symbol(), "b");
        let clipped_area = Rect::new(0, 0, 2, 1);
        let mut clipped = ratatui::buffer::Buffer::empty(clipped_area);
        draw_terminal_grid(&mut clipped, clipped_area, parser.screen());
        assert_eq!(clipped[(1, 0)].symbol(), " ");
    }

    #[test]
    fn renders_account_quota_and_context() {
        let mut app = App::new(Config::default(), None);
        let spec = SessionSpec {
            shell: ShellKind::Cmd,
            command: "codex".to_string(),
            cwd: ".".into(),
        };
        let mut session = Session::new(1, spec, Some(123));
        session.agent = AgentKind::Codex;
        session.agent_active = true;
        session.metrics.provider = Some("Codex".to_string());
        session.metrics.context = Some(ContextUsage {
            used: 50,
            limit: 100,
        });
        app.sessions.push(session);
        app.accounts.push(AccountQuota {
            provider: "Codex".to_string(),
            account: Some("codex".to_string()),
            windows: vec![QuotaWindow {
                label: "5h".to_string(),
                used_percent: 25.0,
                resets_at: None,
            }],
            balance: None,
            updated_at: None,
            source: MetricsSource::SessionFile,
        });
        let (events, _receiver) = std::sync::mpsc::channel();
        let runtime = Runtime::new(events, 100);
        let backend = TestBackend::new(120, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| draw(frame, &app, &runtime)).unwrap();
        let content: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(content.contains("Codex"));
        assert!(content.contains("5h"));
        assert!(content.contains("75% left"));
        assert!(content.contains("ctx 50%"));
    }

    #[test]
    fn renders_model_and_context_limit_without_usage() {
        let mut app = App::new(Config::default(), None);
        let spec = SessionSpec {
            shell: ShellKind::Cmd,
            command: "qoder".to_string(),
            cwd: ".".into(),
        };
        let mut session = Session::new(1, spec, Some(123));
        session.agent = AgentKind::Qoder;
        session.agent_active = true;
        session.metrics.provider = Some("Qoder".to_string());
        session.metrics.api_provider = Some("Qoder CN".to_string());
        session.metrics.model = Some("deepseek/deepseek-flash-pg".to_string());
        session.metrics.session_name = Some("fix-login".to_string());
        session.metrics.context_limit = Some(1_000_000);
        app.sessions.push(session);
        let (events, _receiver) = std::sync::mpsc::channel();
        let runtime = Runtime::new(events, 100);
        let backend = TestBackend::new(120, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| draw(frame, &app, &runtime)).unwrap();
        let content: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(content.contains("ctx —/1M"));
        assert!(content.contains("deepseek-flash-pg"));
        assert!(content.contains("Qoder CN"));
        assert!(content.contains("fix-login"));
    }

    #[test]
    fn renders_group_header_stats_overlay_and_search_bar() {
        let mut app = App::new(Config::default(), None);
        let spec = SessionSpec {
            shell: ShellKind::Cmd,
            command: String::new(),
            cwd: "D:/work/demo".into(),
        };
        let mut session = Session::new(1, spec, Some(123));
        session.custom_title = Some("Build".to_string());
        session.note = Some("wait".to_string());
        app.sessions.push(session);
        app.recent_cwds.push("D:/work/demo".into());
        app.stats.record(StatsEntry {
            at: 1_700_000_000,
            agent: "Codex".to_string(),
            model: Some("gpt".to_string()),
            session_name: None,
            context_percent: Some(12.0),
            token_input: Some(1200),
            token_output: Some(80),
            token_cached: Some(400),
            tokens_total: Some(1280),
            quota: None,
        });
        app.stats.record_tool(ToolCallEntry {
            at: 1_700_000_000,
            agent: "Codex".to_string(),
            model: Some("gpt".to_string()),
            session_name: None,
            tool: "shell".to_string(),
            detail: "shell: cargo test".to_string(),
        });
        app.show_stats = true;
        app.open_search(
            1,
            vec![crate::app::SearchLine::plain("hello world".to_string())],
        );
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('e'),
            crossterm::event::KeyModifiers::NONE,
        ));
        let (events, _receiver) = std::sync::mpsc::channel();
        let runtime = Runtime::new(events, 100);
        let backend = TestBackend::new(120, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| draw(frame, &app, &runtime)).unwrap();
        let content: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(content.contains("demo"), "{content}");
        assert!(content.contains("Agent"));
        assert!(content.contains("tokens"));
        assert!(content.contains("shell"));
        assert!(content.contains("Shift+Enter"));
    }

    #[test]
    fn renders_workspace_under_session_list() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("folder")).unwrap();
        std::fs::write(dir.path().join("notes.txt"), "hello").unwrap();
        let mut app = App::new(Config::default(), None);
        let spec = SessionSpec {
            shell: ShellKind::Cmd,
            command: String::new(),
            cwd: dir.path().to_owned(),
        };
        let mut session = Session::new(1, spec, None);
        session.shell_cwd = Some(dir.path().to_owned());
        app.sessions.push(session);
        app.sync_workspace();
        assert_eq!(app.workspace.items.len(), 2);
        assert!(app.workspace.items[0].is_dir);
        assert_eq!(app.workspace.items[1].name, "notes.txt");
        let area = Rect::new(0, 0, 120, 30);
        let terminal = terminal_area(area);
        let workspace = workspace_area(area);
        assert!(workspace.x == 0 && workspace.width <= LIST_WIDTH);
        assert!(workspace.y >= 3 && workspace.height >= 5);
        assert!(terminal.x >= LIST_WIDTH && workspace.x + workspace.width <= terminal.x);
        assert!(!list_contains(area, 2, workspace.y + 1));
        let (events, _receiver) = std::sync::mpsc::channel();
        let runtime = Runtime::new(events, 100);
        let backend = TestBackend::new(120, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| draw(frame, &app, &runtime)).unwrap();
        let content: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(content.contains("工") && content.contains("区"));
        assert!(content.contains("notes.txt"));
        let rows: Vec<u16> = app
            .workspace_hit_rows
            .borrow()
            .iter()
            .map(|(row, _)| *row)
            .collect();
        assert!(!rows.is_empty());
        let target = app.workspace_target_at(rows[0]).unwrap().unwrap();
        assert_eq!(app.click_workspace_item(target).unwrap(), None);
        assert_eq!(app.workspace.current.as_path(), dir.path());
        assert_eq!(
            app.workspace_selected.as_deref(),
            Some(dir.path().join("folder").as_path())
        );
        assert_eq!(app.click_workspace_item(target).unwrap(), None);
        assert!(app.workspace.current.ends_with("folder"));
    }

    #[test]
    fn renders_scrollbars_when_list_and_workspace_overflow() {
        let dir = tempfile::tempdir().unwrap();
        for index in 0..30 {
            std::fs::write(dir.path().join(format!("file-{index:02}.txt")), "x").unwrap();
        }
        let mut app = App::new(Config::default(), None);
        for index in 0..20 {
            let spec = SessionSpec {
                shell: ShellKind::Cmd,
                command: String::new(),
                cwd: dir.path().to_owned(),
            };
            let mut session = Session::new(index + 1, spec, None);
            session.custom_title = Some(format!("session-{index:02}"));
            session.shell_cwd = Some(dir.path().to_owned());
            app.sessions.push(session);
        }
        app.sync_workspace();
        let area = Rect::new(0, 0, 120, 30);
        let left = left_column(area).unwrap();
        let (list_area, workspace) = split_left(left);
        let list_bar_x = list_area.x + list_area.width - 2;
        let workspace_bar_x = workspace.x + workspace.width - 2;
        let (events, _receiver) = std::sync::mpsc::channel();
        let runtime = Runtime::new(events, 100);
        let backend = TestBackend::new(120, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| draw(frame, &app, &runtime)).unwrap();
        let buffer = terminal.backend().buffer();
        let symbol = |x: u16, y: u16| buffer.content[(y * 120 + x) as usize].symbol().to_string();
        let list_has_thumb: bool = (list_area.y + 1..list_area.y + list_area.height - 1)
            .any(|y| symbol(list_bar_x, y) == "█");
        let workspace_has_thumb: bool = (workspace.y + 2..workspace.y + workspace.height - 1)
            .any(|y| symbol(workspace_bar_x, y) == "█");
        assert!(list_has_thumb, "session list scrollbar thumb missing");
        assert!(workspace_has_thumb, "workspace scrollbar thumb missing");
    }

    #[test]
    fn revisit_long_form() {
        let mut a = App::new(Config::default(), None);
        a.open_new_session();
        let cmd = format!("echo {} END_MARKER", "arg ".repeat(125));
        a.handle_paste(cmd.clone());
        let mut t = Terminal::new(TestBackend::new(100, 30)).unwrap();
        let rt = crate::pty::Runtime::new(std::sync::mpsc::channel().0, 10);
        t.draw(|f| draw(f, &a, &rt)).unwrap();
        let rendered: String = t
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert_eq!(a.form.command, cmd);
        assert!(
            rendered.contains("END_MARKER"),
            "command tail is outside the rendered popup"
        );
    }

    #[test]
    fn check126_list_bottom() {
        let mut a = App::new(Config::default(), None);
        for id in 1..=15 {
            a.sessions.push(Session::new(
                id,
                SessionSpec {
                    shell: ShellKind::Cmd,
                    command: String::new(),
                    cwd: ".".into(),
                },
                None,
            ));
        }
        let rt = Runtime::new(std::sync::mpsc::channel().0, 100);
        let mut t = Terminal::new(TestBackend::new(150, 36)).unwrap();
        a.selected = 0;
        t.draw(|f| draw(f, &a, &rt)).unwrap();
        let count = |id| {
            (0..36)
                .filter(|&y| a.list_target_at(y) == Some(Some(id)))
                .count()
        };
        let expected = count(0);
        assert!(expected >= 2);
        a.selected = 14;
        t.draw(|f| draw(f, &a, &rt)).unwrap();
        let visible = (0..36)
            .filter(|&y| a.list_target_at(y) == Some(Some(14)))
            .count();
        assert_eq!(visible, expected);
    }
    #[test]
    fn check126_empty_form_cursor() {
        use ratatui::backend::Backend;
        let mut a = App::new(Config::default(), None);
        a.open_new_session();
        let rt = Runtime::new(std::sync::mpsc::channel().0, 100);
        let mut t = Terminal::new(TestBackend::new(140, 40)).unwrap();
        t.draw(|f| draw(f, &a, &rt)).unwrap();
        let before = t.backend_mut().get_cursor_position().unwrap();
        a.handle_paste("x".into());
        t.draw(|f| draw(f, &a, &rt)).unwrap();
        let after = t.backend_mut().get_cursor_position().unwrap();
        assert_eq!((before.x + 1, before.y), (after.x, after.y));
    }

    #[test]
    fn check126_narrow_layout() {
        let area = Rect::new(0, 0, 58, 32);
        let main = Rect::new(0, ACCOUNT_HEIGHT, 58, 32 - ACCOUNT_HEIGHT - STATUS_HEIGHT);
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Length(LIST_WIDTH), Constraint::Min(20)])
            .split(main);
        let actual = Block::default().borders(Borders::ALL).inner(cols[1]);
        assert_eq!(terminal_area(area), actual);
    }
    #[test]
    fn check126_stale_list_hit() {
        let mut a = App::new(Config::default(), None);
        for id in 1..=3 {
            a.sessions.push(Session::new(
                id,
                SessionSpec {
                    shell: ShellKind::Cmd,
                    command: String::new(),
                    cwd: ".".into(),
                },
                None,
            ));
        }
        let rt = Runtime::new(std::sync::mpsc::channel().0, 100);
        let mut t = Terminal::new(TestBackend::new(140, 40)).unwrap();
        t.draw(|f| draw(f, &a, &rt)).unwrap();
        let y = (0..40)
            .find(|&y| a.list_target_at(y) == Some(Some(1)))
            .unwrap();
        a.remove_session(1);
        let target = a
            .list_target_at(y)
            .flatten()
            .and_then(|i| a.sessions.get(i))
            .map(|s| s.id);
        assert!(
            target.is_none() || target == Some(2),
            "stale click redirects from 2 to {target:?}"
        );
    }

    #[test]
    fn check126_workspace_bar_click() {
        let d = tempfile::tempdir().unwrap();
        for i in 0..30 {
            std::fs::write(d.path().join(format!("{i:02}.txt")), b"").unwrap();
        }
        let mut a = App::new(Config::default(), None);
        a.sessions.push(Session::new(
            1,
            SessionSpec {
                shell: ShellKind::Cmd,
                command: String::new(),
                cwd: d.path().to_owned(),
            },
            None,
        ));
        a.sync_workspace();
        let rt = Runtime::new(std::sync::mpsc::channel().0, 100);
        let mut t = Terminal::new(TestBackend::new(140, 40)).unwrap();
        t.draw(|f| draw(f, &a, &rt)).unwrap();
        let area = workspace_area(Rect::new(0, 0, 140, 40));
        let x = area.right() - 2;
        let y = (area.top()..area.bottom())
            .find(|&y| t.backend().buffer()[(x, y)].symbol() == "█")
            .unwrap();
        assert!(crate::mouse_over(x, y, area));
        let Some(Some(index)) = a.workspace_target_at(y) else {
            return;
        };
        a.click_workspace_item(index).unwrap();
        let file = a.click_workspace_item(index).unwrap();
        assert!(file.is_none(), "scrollbar triggered an open action");
    }

    fn draw127() -> (tempfile::TempDir, App, Terminal<TestBackend>, Rect, Rect) {
        let d = tempfile::tempdir().unwrap();
        for i in 0..30 {
            std::fs::write(d.path().join(format!("{i:02}.txt")), b"").unwrap();
        }
        let mut a = App::new(Config::default(), None);
        for id in 1..=15 {
            a.sessions.push(Session::new(
                id,
                SessionSpec {
                    shell: ShellKind::Cmd,
                    command: String::new(),
                    cwd: d.path().to_owned(),
                },
                None,
            ));
        }
        a.sync_workspace();
        let rt = Runtime::new(std::sync::mpsc::channel().0, 100);
        let mut t = Terminal::new(TestBackend::new(140, 40)).unwrap();
        t.draw(|f| draw(f, &a, &rt)).unwrap();
        let (list, ws) = split_left(left_column(Rect::new(0, 0, 140, 40)).unwrap());
        (d, a, t, list, ws)
    }
    #[test]
    fn check127_bar_control() {
        let (_d, a, t, _, ws) = draw127();
        let x = ws.right() - 2;
        let mut thumb = false;
        let mut rail = false;
        for y in ws.top() + 2..ws.bottom() - 1 {
            if a.workspace_target_at_position(y, x - 1).flatten().is_some() {
                let c = t.backend().buffer()[(x, y)].symbol();
                thumb |= c == "█";
                rail |= c == "│";
                assert!(a.workspace_target_at_position(y, x).flatten().is_none());
            }
        }
        assert!(thumb && rail);
    }
    #[test]
    fn check127_workspace_border() {
        let (_d, mut a, t, _, ws) = draw127();
        let x = ws.right() - 1;
        let y = (ws.top() + 2..ws.bottom() - 1)
            .find(|&y| a.workspace_target_at_position(y, x - 2).flatten().is_some())
            .unwrap();
        assert!(crate::mouse_over(x, y, ws));
        assert_eq!(t.backend().buffer()[(x, y)].symbol(), "│");
        if let Some(i) = a.workspace_target_at_position(y, x).flatten() {
            a.click_workspace_item(i).unwrap();
            assert!(
                a.click_workspace_item(i).unwrap().is_none(),
                "border opened file index {i}"
            );
        }
    }
    #[test]
    fn check127_list_rail() {
        let (_d, a, t, list, _) = draw127();
        let x = list.right() - 2;
        for y in list.top() + 1..list.bottom() - 1 {
            if t.backend().buffer()[(x, y)].symbol() == "│"
                && list_contains(Rect::new(0, 0, 140, 40), x, y)
            {
                if let Some(i) = a.list_target_at(y).flatten() {
                    assert_eq!(i, a.selected, "scroll track click changes session");
                }
            }
        }
    }
}
