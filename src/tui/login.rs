//! First-run and re-login screen.
//!
//! Supports two login modes:
//! 1. **QR Code Login** (default): fetches a Baidu Passport login QR code,
//!    renders it as high-contrast Unicode half-blocks in the terminal, polls
//!    for confirmation, exchanges `BDUSS` + `pan.baidu.com` `STOKEN`, and
//!    validates online via `whoami`.
//! 2. **Cookie / Config Import**: collects browser Cookie (`BDUSS` + `STOKEN`)
//!    or an existing plaintext `pcstui.json`, validates online, and writes the
//!    config with automatic backup.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use crossterm::event::{Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use futures::StreamExt;
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use unicode_width::UnicodeWidthStr;

use crate::api::BaiduClient;
use crate::api::qr_login::{QrLoginClient, QrLoginSession, QrPollStatus, cleanup_qr_png};
use crate::api::qrcode::QrMatrix;
use crate::config::{
    Account, RuntimeConfig, expand_tilde, normalize_secret, parse_cookie_bundle,
};

const ACCENT: Color = Color::Rgb(90, 200, 250);
const OK: Color = Color::Rgb(110, 220, 150);
const WARN: Color = Color::Rgb(250, 200, 90);
const ERR: Color = Color::Rgb(250, 110, 110);
const MUTED: Color = Color::Rgb(130, 140, 150);
const BG: Color = Color::Rgb(18, 22, 26);

const FIELD_COUNT: usize = 3;
const BDUSS: usize = 0;
const STOKEN: usize = 1;
const IMPORT: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoginMode {
    QrCode,
    Cookie,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QrStage {
    Loading,
    Ready,
    Scanned,
    Exchanging,
    Expired,
    Failed,
}

enum LoginOutcome {
    QrReady {
        generation: u64,
        matrix: QrMatrix,
        qr_url: String,
        png_path: Option<PathBuf>,
    },
    QrScanned {
        generation: u64,
    },
    QrExchanging {
        generation: u64,
    },
    QrExpired {
        generation: u64,
    },
    QrError {
        generation: u64,
        message: String,
    },
    Success(Box<RuntimeConfig>),
    Error(String),
}

#[derive(Default)]
struct FieldState {
    value: String,
    cursor: usize,
}

impl FieldState {
    fn char_count(&self) -> usize {
        self.value.chars().count()
    }

    fn byte_at(&self, char_index: usize) -> usize {
        self.value
            .char_indices()
            .nth(char_index)
            .map(|(byte, _)| byte)
            .unwrap_or(self.value.len())
    }

    fn insert(&mut self, ch: char) {
        let byte = self.byte_at(self.cursor);
        self.value.insert(byte, ch);
        self.cursor += 1;
    }

    fn insert_text(&mut self, text: &str) {
        for ch in text.chars().filter(|ch| !ch.is_control()) {
            self.insert(ch);
        }
    }

    fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let end = self.byte_at(self.cursor);
        self.cursor -= 1;
        let start = self.byte_at(self.cursor);
        self.value.replace_range(start..end, "");
    }

    fn delete(&mut self) {
        if self.cursor >= self.char_count() {
            return;
        }
        let start = self.byte_at(self.cursor);
        let end = self.byte_at(self.cursor + 1);
        self.value.replace_range(start..end, "");
    }

    fn delete_word_left(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let chars: Vec<char> = self.value.chars().collect();
        let mut start = self.cursor;
        while start > 0 && chars[start - 1].is_whitespace() {
            start -= 1;
        }
        while start > 0 && !chars[start - 1].is_whitespace() {
            start -= 1;
        }
        let start_byte = self.byte_at(start);
        let end_byte = self.byte_at(self.cursor);
        self.value.replace_range(start_byte..end_byte, "");
        self.cursor = start;
    }

    fn clear(&mut self) {
        self.value.clear();
        self.cursor = 0;
    }

    fn left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    fn right(&mut self) {
        if self.cursor < self.char_count() {
            self.cursor += 1;
        }
    }

    fn home(&mut self) {
        self.cursor = 0;
    }

    fn end(&mut self) {
        self.cursor = self.char_count();
    }
}

struct LoginApp {
    config: RuntimeConfig,
    mode: LoginMode,
    fields: [FieldState; FIELD_COUNT],
    focus: usize,
    status: Option<(String, bool)>,
    busy: bool,
    quit: bool,
    done: Option<RuntimeConfig>,
    tx: mpsc::UnboundedSender<LoginOutcome>,
    qr_stage: QrStage,
    qr_matrix: Option<QrMatrix>,
    qr_url: Option<String>,
    qr_png_path: Option<PathBuf>,
    qr_generation: u64,
    qr_cancel: Option<CancellationToken>,
    tick: u64,
}

impl LoginApp {
    fn new(config: RuntimeConfig, tx: mpsc::UnboundedSender<LoginOutcome>) -> Self {
        Self {
            config,
            mode: LoginMode::QrCode,
            fields: Default::default(),
            focus: BDUSS,
            status: None,
            busy: false,
            quit: false,
            done: None,
            tx,
            qr_stage: QrStage::Loading,
            qr_matrix: None,
            qr_url: None,
            qr_png_path: None,
            qr_generation: 0,
            qr_cancel: None,
            tick: 0,
        }
    }

    fn field(&mut self) -> &mut FieldState {
        &mut self.fields[self.focus]
    }

    fn next_field(&mut self) {
        self.focus = (self.focus + 1) % FIELD_COUNT;
    }

    fn previous_field(&mut self) {
        self.focus = (self.focus + FIELD_COUNT - 1) % FIELD_COUNT;
    }

    fn cancel_qr(&mut self) {
        if let Some(token) = self.qr_cancel.take() {
            token.cancel();
        }
    }

    fn switch_mode(&mut self, next: LoginMode) {
        if self.mode == next || self.busy {
            return;
        }
        self.mode = next;
        match next {
            LoginMode::QrCode => {
                if self.qr_matrix.is_none() || matches!(self.qr_stage, QrStage::Expired | QrStage::Failed) {
                    self.start_qr_login();
                }
            }
            LoginMode::Cookie => {
                self.cancel_qr();
                self.status = None;
            }
        }
    }

    fn start_qr_login(&mut self) {
        self.cancel_qr();
        self.qr_generation = self.qr_generation.wrapping_add(1);
        let generation = self.qr_generation;
        let cancel = CancellationToken::new();
        self.qr_cancel = Some(cancel.clone());
        self.qr_stage = QrStage::Loading;
        self.qr_matrix = None;
        self.status = Some(("正在获取百度登录二维码…".to_string(), false));

        let config = self.config.clone();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            run_qr_login_worker(config, generation, cancel, tx).await;
        });
    }

    fn handle_key(&mut self, key: KeyEvent) {
        // Always allow escape or Ctrl+C, even while an online check is in flight.
        if key.code == KeyCode::Esc
            || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL))
        {
            self.cancel_qr();
            self.quit = true;
            return;
        }
        if key.code == KeyCode::F(2)
            || (key.code == KeyCode::Char('t') && key.modifiers.contains(KeyModifiers::CONTROL))
        {
            let next = match self.mode {
                LoginMode::QrCode => LoginMode::Cookie,
                LoginMode::Cookie => LoginMode::QrCode,
            };
            self.switch_mode(next);
            return;
        }
        if self.busy {
            return;
        }
        match self.mode {
            LoginMode::QrCode => match key.code {
                KeyCode::Tab | KeyCode::Right | KeyCode::Char('2') => {
                    self.switch_mode(LoginMode::Cookie);
                }
                KeyCode::Char('r') | KeyCode::Char('R') | KeyCode::Enter => {
                    self.start_qr_login();
                }
                _ => {}
            },
            LoginMode::Cookie => match key.code {
                KeyCode::Tab | KeyCode::Down => self.next_field(),
                KeyCode::BackTab | KeyCode::Up => self.previous_field(),
                KeyCode::Enter => self.submit_cookie_or_import(),
                KeyCode::Backspace => self.field().backspace(),
                KeyCode::Delete => self.field().delete(),
                KeyCode::Left => self.field().left(),
                KeyCode::Right => self.field().right(),
                KeyCode::Home => self.field().home(),
                KeyCode::End => self.field().end(),
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.field().clear()
                }
                KeyCode::Char('w') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.field().delete_word_left()
                }
                KeyCode::Char(ch)
                    if !key.modifiers.contains(KeyModifiers::CONTROL)
                        && !key.modifiers.contains(KeyModifiers::ALT) =>
                {
                    self.field().insert(ch)
                }
                _ => {}
            },
        }
    }

    fn handle_paste(&mut self, text: &str) {
        if !self.busy {
            if self.mode == LoginMode::QrCode {
                // Pasting a cookie directly on the QR tab seamlessly jumps to Cookie mode.
                self.switch_mode(LoginMode::Cookie);
                self.focus = BDUSS;
            }
            self.field().insert_text(text);
        }
    }

    fn submit_cookie_or_import(&mut self) {
        if self.busy {
            return;
        }
        let import = self.fields[IMPORT].value.trim();
        if !import.is_empty() {
            self.submit_import(import.to_string());
            return;
        }

        let (bduss, stoken, baiduid) =
            parse_fields(&self.fields[BDUSS].value, &self.fields[STOKEN].value);
        let bduss = match normalize_secret(&bduss, "BDUSS") {
            Ok(value) => value,
            Err(err) => {
                self.status = Some((format!("{err:#}"), true));
                self.focus = BDUSS;
                return;
            }
        };
        let stoken = match normalize_secret(&stoken, "STOKEN") {
            Ok(value) => value,
            Err(err) => {
                self.status = Some((format!("{err:#}"), true));
                self.focus = STOKEN;
                return;
            }
        };
        let mut config = self.config.clone();
        config.set_account(Account {
            uid: 0,
            name: String::new(),
            bduss,
            stoken,
            baiduid,
            access_token: String::new(),
        });
        self.spawn_validation(config);
    }

    fn submit_import(&mut self, import: String) {
        let path = expand_tilde(Path::new(&import));
        let mut config = self.config.clone();
        if let Err(err) = config.adopt_file(&path) {
            self.status = Some((format!("读取配置失败: {err:#}"), true));
            return;
        }
        self.spawn_validation(config);
    }

    fn spawn_validation(&mut self, mut config: RuntimeConfig) {
        self.busy = true;
        self.status = Some(("正在验证账号…".to_string(), false));
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let outcome = match BaiduClient::new(&config) {
                Ok(client) => match client.whoami().await {
                    Ok(user) => {
                        if let Some(account) = config.file.account.as_mut() {
                            account.uid = user.uk;
                            if account.name.is_empty() {
                                account.name = user.best_name().to_string();
                            }
                        }
                        match config.save_with_backup() {
                            Ok(_) => LoginOutcome::Success(Box::new(config)),
                            Err(err) => LoginOutcome::Error(format!("保存配置失败: {err:#}")),
                        }
                    }
                    Err(err) => LoginOutcome::Error(format!("登录验证失败: {err}")),
                },
                Err(err) => LoginOutcome::Error(format!("客户端初始化失败: {err}")),
            };
            let _ = tx.send(outcome);
        });
    }

    fn handle_outcome(&mut self, outcome: LoginOutcome) {
        match outcome {
            LoginOutcome::QrReady {
                generation,
                matrix,
                qr_url,
                png_path,
            } => {
                if generation != self.qr_generation {
                    return;
                }
                self.qr_matrix = Some(matrix);
                self.qr_url = Some(qr_url);
                self.qr_png_path = png_path;
                self.qr_stage = QrStage::Ready;
                self.status = Some(("请使用手机百度 / 百度网盘 App 扫码登录".to_string(), false));
            }
            LoginOutcome::QrScanned { generation } => {
                if generation != self.qr_generation {
                    return;
                }
                self.qr_stage = QrStage::Scanned;
                self.status = Some(("已扫码，请在手机端点击确认登录…".to_string(), false));
            }
            LoginOutcome::QrExchanging { generation } => {
                if generation != self.qr_generation {
                    return;
                }
                self.qr_stage = QrStage::Exchanging;
                self.busy = true;
                self.status = Some(("手机已确认，正在换取凭据并在线验证…".to_string(), false));
            }
            LoginOutcome::QrExpired { generation } => {
                if generation != self.qr_generation {
                    return;
                }
                self.qr_stage = QrStage::Expired;
                self.status = Some(("二维码已过期，按 r 刷新或按 Tab 切换 Cookie 登录".to_string(), true));
            }
            LoginOutcome::QrError {
                generation,
                message,
            } => {
                if generation != self.qr_generation {
                    return;
                }
                self.busy = false;
                self.qr_stage = QrStage::Failed;
                self.status = Some((message, true));
            }
            LoginOutcome::Success(config) => {
                self.busy = false;
                self.cancel_qr();
                self.status = Some((format!("登录成功: {}", config.redacted_summary()), false));
                self.done = Some(*config);
            }
            LoginOutcome::Error(message) => {
                self.busy = false;
                self.status = Some((message, true));
            }
        }
    }
}

async fn run_qr_login_worker(
    mut config: RuntimeConfig,
    generation: u64,
    cancel: CancellationToken,
    tx: mpsc::UnboundedSender<LoginOutcome>,
) {
    let mut qr_client = match QrLoginClient::new(Some(&config.file.user_agent)) {
        Ok(client) => client,
        Err(err) => {
            let _ = tx.send(LoginOutcome::QrError {
                generation,
                message: format!("{err:#}"),
            });
            return;
        }
    };

    let session: QrLoginSession = tokio::select! {
        _ = cancel.cancelled() => return,
        res = qr_client.request_qr_session(Some(&config.paths.tmp_dir)) => match res {
            Ok(session) => session,
            Err(err) => {
                let _ = tx.send(LoginOutcome::QrError {
                    generation,
                    message: format!("{err:#}（可按 r 重试或 Tab 切换 Cookie 登录）"),
                });
                return;
            }
        }
    };

    let _ = tx.send(LoginOutcome::QrReady {
        generation,
        matrix: session.matrix.clone(),
        qr_url: session.qr_url.clone(),
        png_path: session.png_path.clone(),
    });

    let ticket = loop {
        if cancel.is_cancelled() {
            return;
        }
        let poll = tokio::select! {
            _ = cancel.cancelled() => return,
            res = qr_client.poll_once(&session) => res,
        };
        match poll {
            Ok(QrPollStatus::Waiting) => {
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    _ = tokio::time::sleep(Duration::from_millis(300)) => {}
                }
            }
            Ok(QrPollStatus::Scanned) => {
                let _ = tx.send(LoginOutcome::QrScanned { generation });
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    _ = tokio::time::sleep(Duration::from_millis(300)) => {}
                }
            }
            Ok(QrPollStatus::Expired) => {
                let _ = tx.send(LoginOutcome::QrExpired { generation });
                return;
            }
            Ok(QrPollStatus::Confirmed { ticket }) => break ticket,
            Err(err) => {
                let _ = tx.send(LoginOutcome::QrError {
                    generation,
                    message: format!("{err:#}（按 r 刷新重试）"),
                });
                return;
            }
        }
    };

    let _ = tx.send(LoginOutcome::QrExchanging { generation });
    let account = tokio::select! {
        _ = cancel.cancelled() => return,
        res = qr_client.exchange_ticket(&session, &ticket) => match res {
            Ok(account) => account,
            Err(err) => {
                let _ = tx.send(LoginOutcome::QrError {
                    generation,
                    message: format!("{err:#}"),
                });
                return;
            }
        }
    };

    config.set_account(account);
    let verified = tokio::select! {
        _ = cancel.cancelled() => return,
        res = verify_and_save(config) => res,
    };
    match verified {
        Ok(saved) => {
            cleanup_qr_png(session.png_path.as_deref());
            let _ = tx.send(LoginOutcome::Success(Box::new(saved)));
        }
        Err(message) => {
            let _ = tx.send(LoginOutcome::QrError {
                generation,
                message,
            });
        }
    }
}

async fn verify_and_save(mut config: RuntimeConfig) -> std::result::Result<RuntimeConfig, String> {
    let client = BaiduClient::new(&config).map_err(|err| format!("客户端初始化失败: {err}"))?;
    let user = client
        .whoami()
        .await
        .map_err(|err| format!("扫码登录在线验证失败: {err}"))?;
    if let Some(account) = config.file.account.as_mut() {
        account.uid = user.uk;
        if account.name.is_empty() {
            account.name = user.best_name().to_string();
        }
    }
    config
        .save_with_backup()
        .map_err(|err| format!("保存配置失败: {err:#}"))?;
    Ok(config)
}

fn parse_fields(bduss_field: &str, stoken_field: &str) -> (String, String, String) {
    let (bduss, cookie_stoken, baiduid) = parse_cookie_bundle(bduss_field);
    let (stoken_value, _, stoken_baiduid) = parse_cookie_bundle(stoken_field);
    (
        bduss.unwrap_or_default(),
        cookie_stoken.or(stoken_value).unwrap_or_default(),
        baiduid.or(stoken_baiduid).unwrap_or_default(),
    )
}

pub async fn run(config: RuntimeConfig) -> Result<Option<RuntimeConfig>> {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut app = LoginApp::new(config, tx);
    app.start_qr_login();

    let mut terminal = crate::tui::init_login_terminal().context("初始化登录界面失败")?;
    let mut events = EventStream::new();
    let mut ticker = tokio::time::interval(Duration::from_millis(120));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let result = loop {
        if let Err(err) = terminal.draw(|frame| draw(frame, &app)) {
            break Err(anyhow::anyhow!("渲染登录界面失败: {err}"));
        }
        tokio::select! {
            event = events.next() => match event {
                Some(Ok(Event::Key(key))) if key.kind == KeyEventKind::Press => app.handle_key(key),
                Some(Ok(Event::Paste(text))) => app.handle_paste(&text),
                Some(Ok(_)) => {}
                Some(Err(err)) => break Err(anyhow::anyhow!("读取终端事件失败: {err}")),
                None => break Ok(()),
            },
            Some(outcome) = rx.recv() => app.handle_outcome(outcome),
            _ = ticker.tick() => {
                app.tick = app.tick.wrapping_add(1);
            }
        }
        if app.quit || app.done.is_some() {
            break Ok(());
        }
    };

    app.cancel_qr();
    cleanup_qr_png(app.qr_png_path.as_deref());
    let restore = crate::tui::restore_terminal(&mut terminal);
    restore?;
    result?;
    Ok(app.done)
}

fn draw(frame: &mut Frame, app: &LoginApp) {
    let area = frame.area();
    let desired_h = match app.mode {
        LoginMode::QrCode => 26,
        LoginMode::Cookie => 19,
    };
    let width = area.width.saturating_sub(2).clamp(36, 92).min(area.width);
    let height = area.height.saturating_sub(2).clamp(12, desired_h).min(area.height);
    let popup = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(ACCENT))
            .title(Span::styled(
                " pcstui 登录 ",
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            ))
            .style(Style::default().bg(BG)),
        popup,
    );

    let inner = Rect {
        x: popup.x + 2,
        y: popup.y + 1,
        width: popup.width.saturating_sub(4),
        height: popup.height.saturating_sub(2),
    };
    let top_chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(6),
        Constraint::Length(1),
    ])
    .split(inner);

    draw_mode_tabs(frame, top_chunks[0], app.mode);
    match app.mode {
        LoginMode::QrCode => {
            draw_qr_body(frame, top_chunks[2], app);
            draw_qr_footer(frame, top_chunks[3]);
        }
        LoginMode::Cookie => {
            draw_cookie_body(frame, top_chunks[2], app);
            draw_cookie_footer(frame, top_chunks[3]);
        }
    }
}

fn draw_mode_tabs(frame: &mut Frame, area: Rect, mode: LoginMode) {
    let active = Style::default()
        .fg(Color::Black)
        .bg(ACCENT)
        .add_modifier(Modifier::BOLD);
    let inactive = Style::default().fg(MUTED);
    let line = Line::from(vec![
        Span::styled(
            " 1. 扫码登录 (推荐) ",
            if mode == LoginMode::QrCode { active } else { inactive },
        ),
        Span::raw("   "),
        Span::styled(
            " 2. Cookie / 配置导入 ",
            if mode == LoginMode::Cookie { active } else { inactive },
        ),
        Span::raw("   "),
        Span::styled("[F2 / Ctrl+T 切换]", Style::default().fg(MUTED)),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

fn draw_qr_body(frame: &mut Frame, area: Rect, app: &LoginApp) {
    let status_color = match app.qr_stage {
        QrStage::Scanned | QrStage::Exchanging => OK,
        QrStage::Expired | QrStage::Failed => ERR,
        QrStage::Loading => WARN,
        QrStage::Ready => ACCENT,
    };
    let status_text = app
        .status
        .as_ref()
        .map(|(msg, _)| msg.clone())
        .unwrap_or_else(|| "准备扫码…".to_string());

    let Some(matrix) = &app.qr_matrix else {
        let spin = spinner(app.tick);
        let msg = if app.qr_stage == QrStage::Loading {
            format!("{spin} {status_text}")
        } else {
            status_text
        };
        let lines = vec![
            Line::from(""),
            Line::from(Span::styled(msg, Style::default().fg(status_color))),
            Line::from(""),
            Line::from(Span::styled(
                "提示：按 r 重新拉取二维码，或按 Tab 切换到 Cookie 粘贴 / 配置导入。",
                Style::default().fg(MUTED),
            )),
        ];
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
        return;
    };

    // Choose quiet zone that fits the available area.
    let quiet = if matrix.terminal_rows(2) <= area.height as usize
        && matrix.terminal_cols(2) <= area.width as usize
    {
        2
    } else {
        1
    };
    let qr_rows = matrix.terminal_rows(quiet);
    let qr_cols = matrix.terminal_cols(quiet);

    if qr_rows > area.height as usize || qr_cols > area.width as usize {
        // Terminal is too compact for full half-block rendering.
        let mut lines = vec![
            Line::from(Span::styled(
                format!(
                    "当前终端偏小（需要至少 {}×{} 区域渲染二维码），请放大终端窗口。",
                    qr_cols + 6,
                    qr_rows + 6
                ),
                Style::default().fg(WARN),
            )),
            Line::from(""),
            Line::from(vec![
                Span::styled(" ● ", Style::default().fg(status_color)),
                Span::styled(status_text, Style::default().fg(status_color)),
            ]),
        ];
        if let Some(png) = &app.qr_png_path {
            lines.push(Line::from(Span::styled(
                format!("二维码图片已保存: {}", png.display()),
                Style::default().fg(MUTED),
            )));
        }
        lines.push(Line::from(Span::styled(
            "也可直接按 Tab 切换到「Cookie / 配置导入」模式，或在 CLI 运行 `pcstui login --qr`。",
            Style::default().fg(MUTED),
        )));
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
        return;
    }

    let qr_style = Style::default()
        .fg(Color::Rgb(0, 0, 0))
        .bg(Color::Rgb(255, 255, 255));
    let qr_lines: Vec<Line<'static>> = matrix
        .render_half_block_rows(quiet)
        .into_iter()
        .map(|row| Line::from(Span::styled(row, qr_style)))
        .collect();

    if area.width as usize >= qr_cols + 26 {
        let cols = Layout::horizontal([
            Constraint::Length(qr_cols as u16 + 2),
            Constraint::Min(20),
        ])
        .split(area);
        frame.render_widget(Paragraph::new(qr_lines), cols[0]);

        let mut info = vec![
            Line::from(Span::styled(
                "手机扫码登录百度网盘",
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from(""),
            Line::from(Span::styled("1. 打开手机「百度」或「百度网盘」App", Style::default().fg(Color::White))),
            Line::from(Span::styled("2. 扫描左侧二维码并点击确认登录", Style::default().fg(Color::White))),
            Line::from(Span::styled("3. 自动获取 BDUSS/STOKEN 并在线核验", Style::default().fg(MUTED))),
            Line::from(""),
            Line::from(vec![
                Span::styled(" ● ", Style::default().fg(status_color)),
                Span::styled(status_text, Style::default().fg(status_color)),
            ]),
        ];
        if let Some(png) = &app.qr_png_path {
            info.push(Line::from(""));
            info.push(Line::from(Span::styled(
                format!("备用图片: {}", png.display()),
                Style::default().fg(MUTED),
            )));
        }
        info.push(Line::from(""));
        info.push(Line::from(Span::styled(
            "若异地 IP 触发安全验证，直接粘贴 Cookie 或按 Tab 切换手动登录。",
            Style::default().fg(MUTED),
        )));
        frame.render_widget(Paragraph::new(info).wrap(Wrap { trim: false }), cols[1]);
    } else {
        let rows = Layout::vertical([
            Constraint::Length(qr_rows as u16),
            Constraint::Min(1),
        ])
        .split(area);
        frame.render_widget(Paragraph::new(qr_lines).alignment(Alignment::Center), rows[0]);
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(" ● ", Style::default().fg(status_color)),
                Span::styled(status_text, Style::default().fg(status_color)),
            ]))
            .alignment(Alignment::Center)
            .wrap(Wrap { trim: false }),
            rows[1],
        );
    }
}

fn draw_qr_footer(frame: &mut Frame, area: Rect) {
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("r", Style::default().fg(ACCENT)),
            Span::raw(" 刷新二维码  "),
            Span::styled("Tab / F2", Style::default().fg(ACCENT)),
            Span::raw(" 切换 Cookie/导入  "),
            Span::styled("Esc", Style::default().fg(ACCENT)),
            Span::raw(" 退出"),
        ])),
        area,
    );
}

fn draw_cookie_body(frame: &mut Frame, area: Rect, app: &LoginApp) {
    let chunks = Layout::vertical([
        Constraint::Length(3),
        Constraint::Length(3),
        Constraint::Length(3),
        Constraint::Length(3),
        Constraint::Min(2),
    ])
    .split(area);

    let intro = Paragraph::new(vec![
        Line::from(Span::styled(
            "浏览器登录 pan.baidu.com 后，从开发者工具复制 Cookie。",
            Style::default().fg(Color::White),
        )),
        Line::from(Span::styled(
            "可直接把完整 Cookie 粘贴到 BDUSS 字段，会自动拆出 STOKEN 与 BAIDUID。",
            Style::default().fg(MUTED),
        )),
        Line::from(Span::styled(
            "没有凭据？把另一台机器的 pcstui.json 路径填到第三项即可。",
            Style::default().fg(MUTED),
        )),
    ])
    .wrap(Wrap { trim: false });
    frame.render_widget(intro, chunks[0]);

    frame.render_widget(
        field_paragraph(
            "BDUSS",
            &app.fields[BDUSS],
            app.focus == BDUSS,
            true,
            "粘贴 BDUSS 或完整 Cookie",
        ),
        chunks[1],
    );
    frame.render_widget(
        field_paragraph(
            "STOKEN",
            &app.fields[STOKEN],
            app.focus == STOKEN,
            true,
            "粘贴 STOKEN（完整 Cookie 时可留空）",
        ),
        chunks[2],
    );
    frame.render_widget(
        field_paragraph(
            "配置文件",
            &app.fields[IMPORT],
            app.focus == IMPORT,
            false,
            "可选：已有 pcstui.json 的路径",
        ),
        chunks[3],
    );

    let (message, error) = app
        .status
        .clone()
        .unwrap_or_else(|| ("输入凭据后按 Enter 登录".to_string(), false));
    let color = if error {
        ERR
    } else if app.busy {
        ACCENT
    } else {
        OK
    };
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(" ● ", Style::default().fg(color)),
            Span::styled(message, Style::default().fg(color)),
        ]))
        .wrap(Wrap { trim: false }),
        chunks[4],
    );
}

fn draw_cookie_footer(frame: &mut Frame, area: Rect) {
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("Tab/↑↓", Style::default().fg(ACCENT)),
            Span::raw(" 切换项  "),
            Span::styled("Enter", Style::default().fg(ACCENT)),
            Span::raw(" 登录  "),
            Span::styled("F2/Ctrl+T", Style::default().fg(ACCENT)),
            Span::raw(" 返回扫码  "),
            Span::styled("Ctrl+U", Style::default().fg(ACCENT)),
            Span::raw(" 清空  "),
            Span::styled("Esc", Style::default().fg(ACCENT)),
            Span::raw(" 退出"),
        ]))
        .alignment(Alignment::Left),
        area,
    );
}

fn spinner(tick: u64) -> &'static str {
    const FRAMES: [&str; 8] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧"];
    FRAMES[(tick as usize) % FRAMES.len()]
}

fn field_paragraph(
    label: &str,
    state: &FieldState,
    focused: bool,
    masked: bool,
    placeholder: &str,
) -> Paragraph<'static> {
    let marker = if focused { "▸ " } else { "  " };
    let label_style = if focused {
        Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(MUTED)
    };
    let cursor = state.cursor.min(state.char_count());
    let before: String = state.value.chars().take(cursor).collect();
    let after: String = state.value.chars().skip(cursor).collect();
    let before = if masked {
        "•".repeat(before.chars().count())
    } else {
        before
    };
    let after = if masked {
        "•".repeat(after.chars().count())
    } else {
        after
    };
    let cursor_style = Style::default().fg(Color::Black).bg(ACCENT);

    let label_width = UnicodeWidthStr::width(label);
    let label = format!("{label}{}", " ".repeat(12usize.saturating_sub(label_width)));
    let mut spans = vec![
        Span::styled(format!("{marker}{label}"), label_style),
        Span::styled(before, Style::default().fg(Color::White)),
    ];
    if state.value.is_empty() {
        spans.push(Span::styled("▌", cursor_style));
        spans.push(Span::styled(
            format!(" {placeholder}"),
            Style::default().fg(MUTED),
        ));
    } else {
        spans.push(Span::styled("▌", cursor_style));
        spans.push(Span::styled(after, Style::default().fg(Color::White)));
    }
    Paragraph::new(Line::from(spans))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ConfigFile, Paths};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn test_login_app() -> (LoginApp, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let config = RuntimeConfig {
            paths: Paths {
                root: dir.path().to_path_buf(),
                config_dir: dir.path().join("config"),
                config_file: dir.path().join("config/pcstui.json"),
                download_dir: dir.path().join("downloads"),
                tmp_dir: dir.path().join("tmp"),
                upload_state_dir: dir.path().join("config/upload-state"),
                queue_file: dir.path().join("config/queue.json"),
                log_file: dir.path().join("config/logs/pcstui.log"),
            },
            file: ConfigFile::default(),
        };
        let (tx, _rx) = mpsc::unbounded_channel();
        (LoginApp::new(config, tx), dir)
    }

    fn render_buffer(app: &LoginApp, width: u16, height: u16) -> String {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| draw(frame, app)).unwrap();
        let buf = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..height {
            let mut x = 0u16;
            while x < width {
                let sym = buf[(x, y)].symbol();
                out.push_str(sym);
                let w = UnicodeWidthStr::width(sym).max(1) as u16;
                x = x.saturating_add(w);
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn renders_qr_and_cookie_tabs_across_terminal_sizes() {
        let (mut app, _dir) = test_login_app();
        let qr = QrMatrix::encode_str("https://wappass.baidu.com/wp/?qrlogin=&sign=0123456789abcdef0123456789abcdef").unwrap();
        app.qr_matrix = Some(qr);
        app.qr_stage = QrStage::Ready;
        app.status = Some(("请使用手机百度 / 百度网盘 App 扫码登录".to_string(), false));

        // 120x40: side-by-side QR + instructions
        let wide = render_buffer(&app, 120, 40);
        assert!(wide.contains("1. 扫码登录"));
        assert!(wide.contains("手机扫码登录百度网盘"));
        assert!(wide.contains("█") || wide.contains("▀") || wide.contains("▄"));
        assert!(wide.contains("刷新二维码"));

        // 80x24: compact terminal gracefully renders fallback or QR without panicking
        let std80 = render_buffer(&app, 80, 24);
        assert!(std80.contains("pcstui 登录"));
        assert!(std80.contains("刷新二维码"));

        // Cookie tab renders all three fields & switch hint
        app.mode = LoginMode::Cookie;
        let cookie_screen = render_buffer(&app, 90, 30);
        assert!(cookie_screen.contains("BDUSS"));
        assert!(cookie_screen.contains("STOKEN"));
        assert!(cookie_screen.contains("配置文件"));
        assert!(cookie_screen.contains("返回扫码"));
    }

    #[test]
    fn pasting_on_qr_tab_switches_to_cookie_mode() {
        let (mut app, _dir) = test_login_app();
        assert_eq!(app.mode, LoginMode::QrCode);
        app.handle_paste("BDUSS=abc; STOKEN=def; BAIDUID=xyz");
        assert_eq!(app.mode, LoginMode::Cookie);
        let (bduss, stoken, baiduid) =
            parse_fields(&app.fields[BDUSS].value, &app.fields[STOKEN].value);
        assert_eq!(bduss, "abc");
        assert_eq!(stoken, "def");
        assert_eq!(baiduid, "xyz");
    }
}
