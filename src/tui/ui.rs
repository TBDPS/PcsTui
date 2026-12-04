use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Cell, Clear, Paragraph, Row, Table, Wrap};

use crate::api::models::{format_bytes, format_speed, format_timestamp};
use crate::tui::app::{App, Focus, InputKind, RemoteMode, local_time, transfer_summary};
use crate::tui::config_panel::ConfigPanel;

const ACCENT: Color = Color::Rgb(90, 200, 250);
const ACCENT_DIM: Color = Color::Rgb(45, 110, 140);
const OK: Color = Color::Rgb(110, 220, 150);
const WARN: Color = Color::Rgb(250, 200, 90);
const ERR: Color = Color::Rgb(250, 110, 110);
const MUTED: Color = Color::Rgb(130, 140, 150);
const BG_SELECTED: Color = Color::Rgb(38, 70, 88);

pub fn draw(frame: &mut Frame, app: &mut App) {
    let area = frame.area();
    let transfer_height = if app.show_transfers { 10 } else { 0 };
    let chunks = Layout::vertical([
        Constraint::Length(2),
        Constraint::Min(8),
        Constraint::Length(transfer_height),
        Constraint::Length(4),
    ])
    .split(area);

    draw_header(frame, chunks[0], app);
    draw_panes(frame, chunks[1], app);
    if app.show_transfers {
        draw_transfers(frame, chunks[2], app);
    }
    draw_status(frame, chunks[3], app);

    if app.help {
        draw_help(frame, area, app);
    }
    if let Some(panel) = &app.config_panel {
        draw_config_panel(frame, area, app, panel);
    }
    if let Some(input) = &app.input {
        draw_input(frame, area, input);
    }
    if let Some(confirm) = &app.confirm {
        draw_confirm(frame, area, &confirm.title, &confirm.message);
    }
}

fn draw_header(frame: &mut Frame, area: Rect, app: &App) {
    let account = app.account_name();
    let quota = app.quota_line();
    let transfers = transfer_summary(&app.transfers);
    let line1 = Line::from(vec![
        Span::styled(
            format!(" pcstui {} ", crate::VERSION),
            Style::default()
                .fg(Color::Black)
                .bg(ACCENT)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::styled("账号 ", Style::default().fg(MUTED)),
        Span::styled(account, Style::default().fg(Color::White)),
        Span::raw("   "),
        Span::styled("容量 ", Style::default().fg(MUTED)),
        Span::styled(quota, Style::default().fg(OK)),
        Span::raw("   "),
        Span::styled("传输 ", Style::default().fg(MUTED)),
        Span::styled(transfers, Style::default().fg(WARN)),
    ]);
    let remote = clean_name(&app.remote.title_path());
    let mode = match app.focus {
        Focus::Local => "本地",
        Focus::Remote => "远程",
        Focus::Transfers => "传输",
    };
    let line2 = Line::from(vec![
        Span::styled(format!(" 焦点:{mode}  "), Style::default().fg(ACCENT_DIM)),
        Span::styled("远程 ", Style::default().fg(MUTED)),
        Span::styled(remote, Style::default().fg(Color::White)),
        Span::raw("   "),
        Span::styled("本地 ", Style::default().fg(MUTED)),
        Span::styled(
            clean_name(&app.local.cwd.display().to_string()),
            Style::default().fg(Color::White),
        ),
    ]);
    frame.render_widget(
        Paragraph::new(vec![line1, line2]).style(Style::default().bg(Color::Rgb(18, 22, 26))),
        area,
    );
}

fn draw_panes(frame: &mut Frame, area: Rect, app: &mut App) {
    if area.width >= 100 {
        let chunks = Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)])
            .split(area);
        draw_local(frame, chunks[0], app);
        draw_remote(frame, chunks[1], app);
    } else {
        let chunks =
            Layout::vertical([Constraint::Percentage(50), Constraint::Percentage(50)]).split(area);
        draw_local(frame, chunks[0], app);
        draw_remote(frame, chunks[1], app);
    }
}

fn pane_block(title: String, focused: bool) -> Block<'static> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(if focused {
            Style::default().fg(ACCENT)
        } else {
            Style::default().fg(Color::Rgb(70, 78, 86))
        })
        .title(Span::styled(
            title,
            if focused {
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(MUTED)
            },
        ))
}

fn draw_local(frame: &mut Frame, area: Rect, app: &mut App) {
    let mut title = format!(" 本地  {} ", clean_name(&app.local.cwd.display().to_string()));
    if !app.local.filter.is_empty() {
        title.push_str(&format!("[filter: {}] ", clean_name(&app.local.filter)));
    }
    if app.local.show_hidden {
        title.push_str("[隐藏文件] ");
    }
    let block = pane_block(title, app.focus == Focus::Local);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if let Some(error) = &app.local.error {
        frame.render_widget(
            Paragraph::new(error.as_str())
                .style(Style::default().fg(ERR))
                .wrap(Wrap { trim: false }),
            inner,
        );
        return;
    }
    let show_time = inner.width >= 60;
    let indices = app.local.visible_indices();
    let rows = indices
        .iter()
        .enumerate()
        .filter_map(|(position, index)| {
            app.local.entries.get(*index).map(|entry| (position, entry))
        })
        .map(|(position, entry)| {
            let marked = app.marked_local.contains(&entry.path);
            let name = format!(
                "{}{}",
                if marked { "● " } else { "  " },
                clean_name(&entry.name)
            );
            let kind = if entry.is_dir {
                "DIR"
            } else if entry.is_symlink {
                "LNK"
            } else {
                "FILE"
            };
            let size = if entry.is_dir {
                "-".to_string()
            } else {
                format_bytes(entry.size)
            };
            let mut cells = vec![
                Cell::from(quick_index(position)).style(Style::default().fg(ACCENT_DIM)),
                Cell::from(name),
                Cell::from(kind).style(Style::default().fg(if entry.is_dir {
                    ACCENT
                } else {
                    MUTED
                })),
                Cell::from(size).style(Style::default().fg(MUTED)),
            ];
            if show_time {
                cells.push(Cell::from(local_time(entry.modified)).style(Style::default().fg(MUTED)));
            }
            Row::new(cells)
        })
        .collect::<Vec<_>>();

    if rows.is_empty() {
        frame.render_widget(
            Paragraph::new("（空目录）")
                .style(Style::default().fg(MUTED))
                .alignment(Alignment::Center),
            inner,
        );
        return;
    }
    app.local
        .table_state
        .select(Some(app.local.selected.min(rows.len() - 1)));
    let table = if show_time {
        Table::new(
            rows,
            [
                Constraint::Length(3),
                Constraint::Min(16),
                Constraint::Length(5),
                Constraint::Length(8),
                Constraint::Length(16),
            ],
        )
        .header(
            Row::new(["#", "名称", "类型", "大小", "修改时间"])
                .style(Style::default().fg(MUTED).add_modifier(Modifier::BOLD)),
        )
    } else {
        Table::new(
            rows,
            [
                Constraint::Length(3),
                Constraint::Min(16),
                Constraint::Length(5),
                Constraint::Length(8),
            ],
        )
        .header(
            Row::new(["#", "名称", "类型", "大小"])
                .style(Style::default().fg(MUTED).add_modifier(Modifier::BOLD)),
        )
    }
    .row_highlight_style(
        Style::default()
            .bg(BG_SELECTED)
            .fg(Color::White)
            .add_modifier(Modifier::BOLD),
    )
    .highlight_symbol("▶ ");
    frame.render_stateful_widget(table, inner, &mut app.local.table_state);
}

fn draw_remote(frame: &mut Frame, area: Rect, app: &mut App) {
    let loading = if app.remote.loading {
        format!("{} 加载中… ", spinner(app.tick))
    } else {
        String::new()
    };
    let mut title = format!(" 远程  {}{} ", loading, clean_name(&app.remote.title_path()));
    if !app.remote.filter.is_empty() {
        title.push_str(&format!("[filter: {}] ", clean_name(&app.remote.filter)));
    }
    let block = pane_block(title, app.focus == Focus::Remote);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if let Some(error) = &app.remote.error {
        let message = format!("{error}\n\n提示：r 重试 · Backspace 返回上级 · g 跳转路径");
        frame.render_widget(
            Paragraph::new(message)
                .style(Style::default().fg(ERR))
                .wrap(Wrap { trim: false }),
            inner,
        );
        return;
    }
    if app.remote.entries.is_empty() && app.remote.loading {
        frame.render_widget(
            Paragraph::new("正在读取远程目录…")
                .style(Style::default().fg(MUTED))
                .alignment(Alignment::Center),
            inner,
        );
        return;
    }
    let show_time = inner.width >= 60;
    let search_mode = matches!(app.remote.mode, RemoteMode::Search { .. });
    let indices = app.remote.visible_indices();
    let rows = indices
        .iter()
        .enumerate()
        .filter_map(|(position, index)| app.remote.entries.get(*index).map(|item| (position, item)))
        .map(|(position, item)| {
            let absolute = item.absolute_path(&app.remote.cwd);
            let marked = app.marked_remote.contains_key(&absolute);
            let name = if search_mode {
                absolute.clone()
            } else {
                item.name.clone()
            };
            let name = format!("{}{}", if marked { "● " } else { "  " }, clean_name(&name));
            let kind = if matches!(app.remote.mode, RemoteMode::GroupList(_)) {
                "GRP".to_string()
            } else if item.is_dir {
                "DIR".to_string()
            } else {
                item.extension().to_ascii_uppercase()
            };
            let mut cells = vec![
                Cell::from(quick_index(position)).style(Style::default().fg(ACCENT_DIM)),
                Cell::from(name),
                Cell::from(kind).style(Style::default().fg(if item.is_dir {
                    ACCENT
                } else {
                    MUTED
                })),
                Cell::from(if item.is_dir {
                    "-".to_string()
                } else {
                    format_bytes(item.size)
                })
                .style(Style::default().fg(MUTED)),
            ];
            if show_time {
                cells.push(Cell::from(format_timestamp(item.mtime)).style(Style::default().fg(MUTED)));
            }
            Row::new(cells)
        })
        .collect::<Vec<_>>();

    if rows.is_empty() {
        frame.render_widget(
            Paragraph::new("（空目录）")
                .style(Style::default().fg(MUTED))
                .alignment(Alignment::Center),
            inner,
        );
        return;
    }
    app.remote
        .table_state
        .select(Some(app.remote.selected.min(rows.len() - 1)));
    let table = if show_time {
        Table::new(
            rows,
            [
                Constraint::Length(3),
                Constraint::Min(18),
                Constraint::Length(5),
                Constraint::Length(8),
                Constraint::Length(16),
            ],
        )
        .header(
            Row::new(["#", "名称", "类型", "大小", "修改时间"])
                .style(Style::default().fg(MUTED).add_modifier(Modifier::BOLD)),
        )
    } else {
        Table::new(
            rows,
            [
                Constraint::Length(3),
                Constraint::Min(18),
                Constraint::Length(5),
                Constraint::Length(8),
            ],
        )
        .header(
            Row::new(["#", "名称", "类型", "大小"])
                .style(Style::default().fg(MUTED).add_modifier(Modifier::BOLD)),
        )
    }
    .row_highlight_style(
        Style::default()
            .bg(BG_SELECTED)
            .fg(Color::White)
            .add_modifier(Modifier::BOLD),
    )
    .highlight_symbol("▶ ");
    frame.render_stateful_widget(table, inner, &mut app.remote.table_state);
}

fn draw_transfers(frame: &mut Frame, area: Rect, app: &mut App) {
    let title = format!(
        " 传输队列  {}  ·  K 取消 · R 重试 · c 清理 · p 隐藏 ",
        transfer_summary(&app.transfers)
    );
    let block = pane_block(title, app.focus == Focus::Transfers);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if app.transfers.is_empty() {
        frame.render_widget(
            Paragraph::new("暂无传输任务。在本地按 u / 在远程按 d 开始传输。")
                .style(Style::default().fg(MUTED))
                .alignment(Alignment::Center),
            inner,
        );
        return;
    }
    let rows = app
        .transfers
        .iter()
        .enumerate()
        .map(|(position, transfer)| {
            let bar = progress_bar(transfer.ratio(), 13);
            let color = match transfer.status {
                crate::transfer::types::TransferStatus::Completed => OK,
                crate::transfer::types::TransferStatus::Failed => ERR,
                crate::transfer::types::TransferStatus::Cancelled => WARN,
                crate::transfer::types::TransferStatus::Hashing => WARN,
                _ => ACCENT,
            };
            Row::new(vec![
                Cell::from(quick_index(position)).style(Style::default().fg(ACCENT_DIM)),
                Cell::from(transfer.direction.arrow()).style(Style::default().fg(color)),
                Cell::from(clean_name(&transfer.name)),
                Cell::from(bar).style(Style::default().fg(color)),
                Cell::from(format!(
                    "{}/{}",
                    format_bytes(transfer.done),
                    format_bytes(transfer.total)
                ))
                .style(Style::default().fg(MUTED)),
                Cell::from(format_speed(transfer.speed_bps)).style(Style::default().fg(MUTED)),
                Cell::from(transfer.status.label()).style(Style::default().fg(color)),
            ])
        })
        .collect::<Vec<_>>();
    app.transfer_state
        .select(Some(app.transfer_selected.min(rows.len() - 1)));
    let table = Table::new(
        rows,
        [
            Constraint::Length(3),
            Constraint::Length(2),
            Constraint::Min(18),
            Constraint::Length(15),
            Constraint::Length(18),
            Constraint::Length(10),
            Constraint::Length(8),
        ],
    )
    .header(
        Row::new(["#", "", "名称", "进度", "已传/总量", "速度", "状态"])
            .style(Style::default().fg(MUTED)),
    )
    .row_highlight_style(Style::default().bg(BG_SELECTED).fg(Color::White));
    frame.render_stateful_widget(table, inner, &mut app.transfer_state);
}

fn draw_status(frame: &mut Frame, area: Rect, app: &App) {
    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(2),
        Constraint::Length(1),
    ])
    .split(area);
    let bg = Style::default().bg(Color::Rgb(18, 22, 26));
    let color = if app.status.error { ERR } else { OK };
    let line1 = Line::from(vec![
        Span::styled(" ● ", Style::default().fg(color)),
        Span::styled(clean_name(&app.status.text), Style::default().fg(color)),
    ]);
    frame.render_widget(Paragraph::new(line1).style(bg), chunks[0]);

    let metadata = Line::from(vec![
        Span::styled(" ◆ ", Style::default().fg(ACCENT_DIM)),
        Span::styled(clean_name(&app.selected_metadata()), Style::default().fg(MUTED)),
    ]);
    frame.render_widget(
        Paragraph::new(metadata).style(bg).wrap(Wrap { trim: true }),
        chunks[1],
    );

    let hint = match app.focus {
        Focus::Local => "Enter 进入/上传 · u 上传 · x 删除 · / 过滤 · h 隐藏文件",
        Focus::Remote => match app.remote.mode {
            RemoteMode::Share(_) => {
                "Enter 进入/下载 · t 转存网盘 · d 转存并下载 · Space 多选 · Backspace 上级 · Esc 退出"
            }
            RemoteMode::GroupList(_) => "Enter 进入群组 · / 过滤 · r 刷新 · Esc 返回个人网盘",
            RemoteMode::GroupShare(_) => {
                "Enter 进入/下载 · t 转存网盘 · d 转存并下载 · Space 多选 · Backspace 上级 · Esc 退出"
            }
            RemoteMode::Browse | RemoteMode::Search { .. } => {
                "Enter 进入/下载 · d 下载 · S 分享链接 · G 群组 · x 删 · m/c 移/复 · f 搜索"
            }
        },
        Focus::Transfers => "Enter/K 取消 · R 重试失败/取消 · c 清理已完成",
    };
    let line2 = Line::from(vec![
        Span::styled(" Tab ", Style::default().fg(Color::Black).bg(ACCENT_DIM)),
        Span::raw("切换  "),
        Span::styled(hint, Style::default().fg(MUTED)),
        Span::raw("  "),
        Span::styled("p", Style::default().fg(ACCENT)),
        Span::raw(" 传输  "),
        Span::styled("?", Style::default().fg(ACCENT)),
        Span::raw(" 帮助  "),
        Span::styled("q", Style::default().fg(ACCENT)),
        Span::raw(" 退出"),
    ]);
    frame.render_widget(Paragraph::new(line2).style(bg), chunks[2]);
}

fn draw_config_panel(frame: &mut Frame, area: Rect, app: &App, panel: &ConfigPanel) {
    let popup = centered_rect(92, 92, area);
    frame.render_widget(Clear, popup);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(ACCENT))
        .title(" 配置与诊断 ")
        .style(Style::default().bg(Color::Rgb(20, 24, 28)));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let chunks = Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).split(inner);

    let content_area = chunks[0];
    let footer_area = chunks[1];

    let mut lines = vec![
        Line::from(vec![
            Span::styled("账号    ", Style::default().fg(MUTED)),
            Span::raw(app.config.redacted_summary()),
            Span::styled("    版本 ", Style::default().fg(MUTED)),
            Span::raw(format!("pcstui {}", crate::VERSION)),
        ]),
        Line::from(vec![
            Span::styled("配置    ", Style::default().fg(MUTED)),
            Span::raw(app.config.paths.config_file.display().to_string()),
        ]),
        Line::from(vec![
            Span::styled("下载目录", Style::default().fg(MUTED)),
            Span::raw(app.config.download_dir().display().to_string()),
        ]),
        Line::from(vec![
            Span::styled("待办队列", Style::default().fg(MUTED)),
            Span::raw(app.config.paths.queue_file.display().to_string()),
        ]),
        Line::from(vec![
            Span::styled("上传断点", Style::default().fg(MUTED)),
            Span::raw(app.config.paths.upload_state_dir.display().to_string()),
            Span::styled("  远程目录: ", Style::default().fg(MUTED)),
            Span::raw(app.config.file.last_remote_dir.clone()),
        ]),
        Line::from(vec![
            Span::styled("日志文件", Style::default().fg(MUTED)),
            Span::raw(app.config.paths.log_file.display().to_string()),
        ]),
        Line::from(""),
        Line::from(Span::styled(
            "本地检查",
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        )),
    ];
    for check in &panel.checks {
        let (mark, color) = if check.ok { ("✓", OK) } else { ("✗", ERR) };
        lines.push(Line::from(vec![
            Span::styled(format!(" {mark} "), Style::default().fg(color)),
            Span::raw(check.label.clone()),
            Span::styled(
                if check.ok {
                    String::new()
                } else {
                    format!("（{}）", check.hint)
                },
                Style::default().fg(WARN),
            ),
        ]));
    }
    let online = match &app.user {
        Some(user) => format!("{} (uk={})", user.best_name(), user.uk),
        None if app.config.has_account() => "查询中…".to_string(),
        None => "未配置".to_string(),
    };
    let remote = if let Some(error) = &app.remote.error {
        format!("异常：{error}")
    } else if app.remote.loading {
        "刷新中…".to_string()
    } else {
        format!("正常（{} 项）", app.remote.entries.len())
    };
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "在线检查",
        Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
    )));
    lines.push(Line::from(vec![
        Span::styled(" 账号: ", Style::default().fg(MUTED)),
        Span::raw(online),
        Span::styled("   容量: ", Style::default().fg(MUTED)),
        Span::raw(app.quota_line()),
    ]));
    lines.push(Line::from(vec![
        Span::styled(" 根目录: ", Style::default().fg(MUTED)),
        Span::raw(remote),
        Span::styled("   活动传输: ", Style::default().fg(MUTED)),
        Span::raw(app.engine.active_count().to_string()),
    ]));

    if let Some((message, error)) = &panel.message {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            message.clone(),
            Style::default().fg(if *error { ERR } else { OK }),
        )));
    }

    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "导出为明文 JSON；含凭据的导出不会加密，请用 age/gpg 自行加密保管。",
        Style::default().fg(MUTED),
    )));
    lines.push(Line::from(Span::styled(
        "导入会先在线验证账号并备份当前配置；加密文件请先解密为 pcstui.json。",
        Style::default().fg(MUTED),
    )));

    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((panel.scroll as u16, 0)),
        content_area,
    );

    let footer = Line::from(vec![
        key("e"),
        text(" 导出 "),
        key("E"),
        text(" 脱敏 "),
        key("i"),
        text(" 导入 "),
        key("r"),
        text(" 重新登录 "),
        key("d"),
        text(" 刷新 "),
        key("↑↓"),
        text(" 滚动 "),
        key("q/Esc"),
        text(" 关闭"),
    ]);
    frame.render_widget(Paragraph::new(footer), footer_area);
}

fn draw_help(frame: &mut Frame, area: Rect, app: &App) {
    let popup = centered_rect(88, 90, area);
    frame.render_widget(Clear, popup);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(ACCENT))
        .title(" pcstui 快捷键与帮助 ")
        .style(Style::default().bg(Color::Rgb(20, 24, 28)));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    if inner.width >= 70 && inner.height >= 16 {
        // Two-column layout for wide enough terminals (e.g. 90x30)
        let chunks = Layout::vertical([
            Constraint::Length(14),
            Constraint::Length(1),
            Constraint::Min(2),
        ])
        .split(inner);

        let col_chunks =
            Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)])
                .split(chunks[0]);

        let left = vec![
            Line::from(vec![key("Tab"), text("  切换本地/远程/传输面板")]),
            Line::from(vec![key("↑ ↓ / Pg"), text("  移动选择光标")]),
            Line::from(vec![key("1-99"), text("  快速跳转序号")]),
            Line::from(vec![key("Enter/→"), text("  进入目录 / 下载 / 上传")]),
            Line::from(vec![key("Back/←"), text("  返回上级目录")]),
            Line::from(vec![key("Space"), text("  标记 / 取消标记（批量）")]),
            Line::from(vec![key("d"), text("  下载远程选中项")]),
            Line::from(vec![key("u"), text("  上传本地选中项")]),
            Line::from(vec![key("x"), text("  删除选中项（需二次确认）")]),
            Line::from(vec![key("m / c"), text("  移动 / 复制远程选中项")]),
            Line::from(vec![key("R"), text("  重命名远程选中项")]),
            Line::from(vec![key("n / g"), text("  新建远程目录 / 跳转路径")]),
            Line::from(vec![key("S / G / t"), text("  分享链接 / 群组文件 / 转存")]),
        ];

        let right = vec![
            Line::from(vec![key("Tab"), text("  输入框自动补全远程路径")]),
            Line::from(vec![key("/"), text("  过滤当前面板项目")]),
            Line::from(vec![key("f"), text("  搜索网盘文件")]),
            Line::from(vec![key("s"), text("  远程排序 / 本地隐藏点")]),
            Line::from(vec![key("h"), text("  显示 / 隐藏点文件")]),
            Line::from(vec![key("r"), text("  刷新当前面板")]),
            Line::from(vec![key("p"), text("  显示 / 隐藏传输面板")]),
            Line::from(vec![key("C"), text("  配置与诊断面板")]),
            Line::from(vec![key("K / R / c"), text("  传输面板：取消 / 重试 / 清理")]),
            Line::from(vec![key("y"), text("  当前目录启动 Yazi")]),
            Line::from(vec![key("o"), text("  xdg-open 打开本地文件")]),
            Line::from(vec![key("?"), text("  打开 / 关闭帮助")]),
            Line::from(vec![key("q"), text("  退出 pcstui")]),
        ];

        frame.render_widget(Paragraph::new(left), col_chunks[0]);
        frame.render_widget(Paragraph::new(right), col_chunks[1]);

        let notes = vec![
            Line::from(Span::styled(
                "• 危险操作校验 fs_id · 多连接断点存 .pcstui.part.state.json · 待办队列存 config/queue.json",
                Style::default().fg(MUTED),
            )),
            Line::from(vec![
                Span::styled("• ", Style::default().fg(MUTED)),
                key("? / q / Esc / 任意键"),
                text(" 关闭帮助"),
            ]),
        ];
        frame.render_widget(Paragraph::new(notes), chunks[2]);
    } else {
        // Fallback single-column scrollable layout
        let lines = vec![
            Line::from(vec![key("Tab"), text("  切换本地 / 远程 / 传输面板")]),
            Line::from(vec![key("↑ ↓ PgUp PgDn"), text("  移动选择")]),
            Line::from(vec![key("1-99"), text("  快速跳转序号")]),
            Line::from(vec![
                key("Enter / →"),
                text("  进入目录；本地上传；远程下载"),
            ]),
            Line::from(vec![key("Backspace / ←"), text("  返回上级目录")]),
            Line::from(vec![key("Space"), text("  标记 / 取消标记（批量操作）")]),
            Line::from(vec![key("d"), text("  下载远程选中项（仅远程面板）")]),
            Line::from(vec![key("u"), text("  上传本地选中项（仅本地面板）")]),
            Line::from(vec![
                key("x"),
                text("  删除本地/远程选中项（需确认，默认取消）"),
            ]),
            Line::from(vec![
                key("m / c"),
                text("  移动 / 复制远程选中项（仅远程面板）"),
            ]),
            Line::from(vec![key("R"), text("  重命名远程选中项（仅远程面板）")]),
            Line::from(vec![key("n"), text("  新建远程目录（仅远程面板）")]),
            Line::from(vec![key("g"), text("  跳转到远程绝对路径（仅远程面板）")]),
            Line::from(vec![key("S / G"), text("  打开分享链接 / 浏览群组文件（仅远程面板）")]),
            Line::from(vec![key("t / d"), text("  分享/群组视图：t 转存 · d 转存并下载")]),
            Line::from(vec![
                key("Tab"),
                text("  在跳转/移动/复制/新建/重命名输入框中补全远程路径"),
            ]),
            Line::from(vec![key("/"), text("  过滤当前面板（本地/远程）")]),
            Line::from(vec![key("f"), text("  搜索网盘（仅远程面板）")]),
            Line::from(vec![key("s"), text("  远程排序；本地切换隐藏文件")]),
            Line::from(vec![
                key("h"),
                text("  本地显示 / 隐藏点文件（仅本地面板）"),
            ]),
            Line::from(vec![key("r"), text("  刷新当前面板（本地/远程）")]),
            Line::from(vec![key("p"), text("  显示 / 隐藏传输队列")]),
            Line::from(vec![
                key("C"),
                text("  配置与诊断（导出 / 导入 / 重新登录 / 检查）"),
            ]),
            Line::from(vec![
                key("K / R / c"),
                text("  取消 / 重试 / 清理传输任务（仅传输面板）"),
            ]),
            Line::from(vec![
                key("y"),
                text("  在本地当前目录启动 Yazi（仅本地面板）"),
            ]),
            Line::from(vec![
                key("o"),
                text("  用 xdg-open 打开本地文件（仅本地面板）"),
            ]),
            Line::from(vec![key("? / q / Esc"), text("  关闭帮助")]),
            Line::from(""),
            Line::from(Span::styled(
                "危险操作会先按 fs_id 重新确认远程项目身份；项目已变化时整批中止。",
                Style::default().fg(MUTED),
            )),
            Line::from(Span::styled(
                "提示：多连接下载断点保存在 .<文件名>.pcstui.part 与 .state.json；上传断点保存在 config/upload-state/。",
                Style::default().fg(MUTED),
            )),
            Line::from(Span::styled(
                "待办队列保存在 config/queue.json，重启后会自动恢复未完成的传输任务。",
                Style::default().fg(MUTED),
            )),
        ];
        frame.render_widget(
            Paragraph::new(lines).scroll((app.help_scroll as u16, 0)),
            inner,
        );
    }
}

fn draw_input(frame: &mut Frame, area: Rect, input: &crate::tui::app::InputState) {
    let popup = centered_rect_height(70, 8, area);
    frame.render_widget(Clear, popup);
    let kind_hint = match input.kind {
        InputKind::FilterLocal | InputKind::FilterRemote => "Enter 应用 · Esc 取消",
        InputKind::Search => "Enter 搜索 · Esc 取消",
        InputKind::Mkdir => "Tab 补全 · Enter 创建 · Esc 取消",
        InputKind::Goto => "Tab 补全 · Enter 跳转 · Esc 取消",
        InputKind::Rename { .. } => "Tab 补全 · Enter 确认重命名 · Esc 取消",
        InputKind::MoveDest { .. } => "Tab 补全 · Enter 移动 · Esc 取消",
        InputKind::CopyDest { .. } => "Tab 补全 · Enter 复制 · Esc 取消",
        InputKind::OpenShare => "Enter 解析分享链接 · Esc 取消",
        InputKind::SharePassword { .. } => "Enter 提交提取码 · Esc 取消",
        InputKind::SaveShareDest { .. } | InputKind::SaveGroupDest { .. } => {
            "Tab 补全 · Enter 确认目标目录 · Esc 取消"
        }
        InputKind::ExportConfig { redacted } => {
            if redacted {
                "Enter 导出脱敏配置 · Esc 取消"
            } else {
                "Enter 导出含凭据配置 · Esc 取消"
            }
        }
        InputKind::ImportConfig => "Enter 读取并在线验证 · Esc 取消",
    };
    let cursor = input.cursor.min(input.value.chars().count());
    let before = clean_name(&input.value.chars().take(cursor).collect::<String>());
    let after = clean_name(&input.value.chars().skip(cursor).collect::<String>());
    let lines = vec![
        Line::from(Span::styled(
            input.prompt.clone(),
            Style::default().fg(MUTED),
        )),
        Line::from(""),
        Line::from(vec![
            Span::styled("❯ ", Style::default().fg(ACCENT)),
            Span::styled(before, Style::default().fg(Color::White)),
            Span::styled("▌", Style::default().fg(ACCENT)),
            Span::styled(after, Style::default().fg(Color::White)),
        ]),
        Line::from(""),
        Line::from(Span::styled(
            "←/→ 移动光标 · Home/End 行首尾 · Ctrl+W 删除词 · Delete 删除",
            Style::default().fg(MUTED),
        )),
        Line::from(Span::styled(kind_hint, Style::default().fg(MUTED))),
    ];
    frame.render_widget(
        Paragraph::new(lines)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(ACCENT))
                    .title(format!(" {} ", input.title)),
            )
            .style(Style::default().bg(Color::Rgb(20, 24, 28))),
        popup,
    );
}

fn draw_confirm(frame: &mut Frame, area: Rect, title: &str, message: &str) {
    let popup = centered_rect_height(58, 8, area);
    frame.render_widget(Clear, popup);
    let lines = vec![
        Line::from(""),
        Line::from(Span::styled(
            message.to_string(),
            Style::default().fg(Color::White),
        )),
        Line::from(""),
        Line::from(vec![
            Span::styled(" y ", Style::default().fg(Color::Black).bg(ERR)),
            Span::raw(" 确认    "),
            Span::styled(
                " Enter / n / Esc ",
                Style::default().fg(Color::Black).bg(ACCENT_DIM),
            ),
            Span::raw(" 取消（默认）"),
        ]),
    ];
    frame.render_widget(
        Paragraph::new(lines)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(ERR))
                    .title(format!(" {title} ")),
            )
            .wrap(Wrap { trim: false })
            .style(Style::default().bg(Color::Rgb(24, 20, 22))),
        popup,
    );
}

fn key(text: &str) -> Span<'static> {
    Span::styled(
        format!(" {text} "),
        Style::default().fg(Color::Black).bg(ACCENT_DIM),
    )
}

fn text(value: &str) -> Span<'static> {
    Span::raw(value.to_string())
}

fn quick_index(position: usize) -> String {
    if position < 99 {
        format!("{:>2}", position + 1)
    } else {
        "  ".to_string()
    }
}

fn progress_bar(ratio: f64, width: usize) -> String {
    let ratio = ratio.clamp(0.0, 1.0);
    let filled = (ratio * width as f64).round() as usize;
    let mut bar = String::with_capacity(width + 2);
    bar.push('[');
    for index in 0..width {
        if index < filled {
            bar.push('█');
        } else {
            bar.push('░');
        }
    }
    bar.push(']');
    bar
}

fn spinner(tick: u64) -> &'static str {
    const FRAMES: [&str; 8] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧"];
    FRAMES[(tick as usize) % FRAMES.len()]
}

fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    let vertical = Layout::vertical([
        Constraint::Percentage((100 - percent_y) / 2),
        Constraint::Percentage(percent_y),
        Constraint::Percentage((100 - percent_y) / 2),
    ])
    .split(area);
    Layout::horizontal([
        Constraint::Percentage((100 - percent_x) / 2),
        Constraint::Percentage(percent_x),
        Constraint::Percentage((100 - percent_x) / 2),
    ])
    .split(vertical[1])[1]
}

fn centered_rect_height(percent_x: u16, height: u16, area: Rect) -> Rect {
    let height = height.min(area.height);
    let top = area.height.saturating_sub(height) / 2;
    let vertical = Layout::vertical([
        Constraint::Length(top),
        Constraint::Length(height),
        Constraint::Min(0),
    ])
    .split(area);
    Layout::horizontal([
        Constraint::Percentage((100 - percent_x) / 2),
        Constraint::Percentage(percent_x),
        Constraint::Percentage((100 - percent_x) / 2),
    ])
    .split(vertical[1])[1]
}

/// File names come from the remote server and from the local filesystem.
/// Control characters would otherwise reach the terminal and could corrupt the
/// layout or inject escape sequences.
fn clean_name(value: &str) -> String {
    value
        .chars()
        .map(|ch| if ch.is_control() { '�' } else { ch })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_control_characters_from_names() {
        assert_eq!(clean_name("normal.pdf"), "normal.pdf");
        assert_eq!(clean_name("a\u{1b}[31mred"), "a�[31mred");
        assert_eq!(clean_name("line\nbreak"), "line�break");
    }
}
