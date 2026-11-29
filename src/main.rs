use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::Parser;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{
    DefaultTerminal, Frame,
    layout::{Constraint, Layout},
    style::{Modifier, Style, Stylize},
    text::{Line, Span},
    widgets::{Block, List, ListItem, ListState, Paragraph, Wrap},
};
use reqwest::Client;
use rust_decimal::Decimal;
use serde::Deserialize;
use tokio::sync::mpsc;

const API: &str = "https://api.frankfurter.dev/v2";

#[derive(Parser, Debug)]
#[command(version, about = "Конвертер валют в терминале (Frankfurter API v2)")]
struct Cli {
    /// Default Sum
    #[arg(short, long, default_value = "1")]
    amount: Decimal,

    /// ISO-code of value
    #[arg(short, long, default_value = "USD")]
    from: String,

    /// ISO-code of value
    #[arg(short, long, default_value = "EUR")]
    to: String,
}
#[derive(Debug, Clone, Deserialize)]
struct Currency {
    iso_code: String,
    name: String,
}

#[derive(Debug, Clone, Deserialize)]
struct RateResponse {
    date: String,
    #[serde(with = "rust_decimal::serde::float")]
    rate: Decimal,
}

async fn get_body(client: &Client, url: &str) -> Result<String> {
    let resp = client
        .get(url)
        .send()
        .await
        .with_context(|| format!("не удалось выполнить запрос {url}"))?;
    let status = resp.status();
    let body = resp.text().await.context("не удалось прочитать ответ")?;
    if !status.is_success() {
        bail!("Frankfurter вернул {status}: {}", body.trim());
    }
    Ok(body)
}

async fn fetch_currencies(client: &Client) -> Result<Vec<Currency>> {
    let body = get_body(client, &format!("{API}/currencies")).await?;
    let mut list: Vec<Currency> =
        serde_json::from_str(&body).context("неожиданный формат списка валют")?;
    list.sort_by(|a, b| a.iso_code.cmp(&b.iso_code));
    list.dedup_by(|a, b| a.iso_code == b.iso_code);
    Ok(list)
}

async fn fetch_rate(client: &Client, from: &str, to: &str) -> Result<RateResponse> {
    if from == to {
        return Ok(RateResponse {
            date: "—".into(),
            rate: Decimal::ONE,
        });
    }
    let body = get_body(client, &format!("{API}/rate/{from}/{to}")).await?;
    serde_json::from_str(&body).context("неожиданный формат ответа с курсом")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    Amount,
    From,
    To,
}

impl Focus {
    fn next(self) -> Self {
        match self {
            Focus::Amount => Focus::From,
            Focus::From => Focus::To,
            Focus::To => Focus::Amount,
        }
    }
    fn prev(self) -> Self {
        match self {
            Focus::Amount => Focus::To,
            Focus::From => Focus::Amount,
            Focus::To => Focus::From,
        }
    }
}

enum Status {
    Idle,
    Loading,
    Error(String),
}

struct RateInfo {
    from: String,
    to: String,
    rate: Decimal,
    date: String,
}

struct RateMsg {
    seq: u64,
    from: String,
    to: String,
    result: Result<RateResponse, String>,
}

struct App {
    currencies: Vec<Currency>,
    amount: String,
    from: usize,
    to: usize,
    focus: Focus,
    from_state: ListState,
    to_state: ListState,
    search: String,
    rate: Option<RateInfo>,
    status: Status,
    seq: u64,
    fetch_at: Option<Instant>,
    quit: bool,
}

fn fmt_money(d: Decimal) -> String {
    let mut v = d.round_dp(4).normalize();
    if v.scale() < 2 {
        v.rescale(2);
    }
    v.to_string()
}

impl App {
    fn new(currencies: Vec<Currency>, amount: Decimal, from: usize, to: usize) -> Self {
        Self {
            currencies,
            amount: amount.normalize().to_string(),
            from,
            to,
            focus: Focus::Amount,
            from_state: ListState::default(),
            to_state: ListState::default(),
            search: String::new(),
            rate: None,
            status: Status::Loading,
            seq: 0,
            fetch_at: Some(Instant::now()),
            quit: false,
        }
    }

    fn from_code(&self) -> &str {
        &self.currencies[self.from].iso_code
    }

    fn to_code(&self) -> &str {
        &self.currencies[self.to].iso_code
    }

    fn schedule(&mut self, delay_ms: u64) {
        self.fetch_at = Some(Instant::now() + Duration::from_millis(delay_ms));
        self.status = Status::Loading;
    }

    fn fetch_due(&mut self) -> bool {
        if self.fetch_at.is_some_and(|t| Instant::now() >= t) {
            self.fetch_at = None;
            true
        } else {
            false
        }
    }

    fn request_rate(&mut self, client: &Client, tx: &mpsc::UnboundedSender<RateMsg>) {
        self.seq += 1;
        let seq = self.seq;
        let from = self.from_code().to_string();
        let to = self.to_code().to_string();
        let (client, tx) = (client.clone(), tx.clone());
        tokio::spawn(async move {
            let result = fetch_rate(&client, &from, &to)
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(RateMsg {
                seq,
                from,
                to,
                result,
            });
        });
    }

    fn on_rate(&mut self, msg: RateMsg) {
        if msg.seq != self.seq {
            return;
        }
        match msg.result {
            Ok(r) => {
                self.rate = Some(RateInfo {
                    from: msg.from,
                    to: msg.to,
                    rate: r.rate,
                    date: r.date,
                });
                self.status = Status::Idle;
            }
            Err(e) => {
                self.rate = None;
                self.status = Status::Error(e);
            }
        }
    }

    fn amount_value(&self) -> Option<Decimal> {
        let s = self.amount.trim_end_matches('.');
        if s.is_empty() {
            return None;
        }
        let s = if s.starts_with('.') {
            format!("0{s}")
        } else {
            s.to_string()
        };
        s.parse().ok()
    }

    fn swap(&mut self) {
        std::mem::swap(&mut self.from, &mut self.to);
        self.schedule(0);
    }
    fn on_key(&mut self, key: KeyEvent) {
        if key.kind != KeyEventKind::Press {
            return;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => self.quit = true,
            KeyCode::Char('c') if ctrl => self.quit = true,
            KeyCode::Char('r') if ctrl => self.swap(),
            KeyCode::Tab => {
                self.search.clear();
                self.focus = self.focus.next();
            }
            KeyCode::BackTab => {
                self.search.clear();
                self.focus = self.focus.prev();
            }
            KeyCode::Enter => self.schedule(0),
            code => match self.focus {
                Focus::Amount => self.on_amount_key(code),
                _ => self.on_list_key(code),
            },
        }
    }

    fn on_amount_key(&mut self, code: KeyCode) {
        match code {
            KeyCode::Char(c) if c.is_ascii_digit() && self.amount.len() < 18 => self.amount.push(c),
            KeyCode::Char('.' | ',') if !self.amount.contains('.') && self.amount.len() < 18 => {
                self.amount.push('.')
            }
            KeyCode::Backspace => {
                self.amount.pop();
            }
            KeyCode::Delete => self.amount.clear(),
            _ => {}
        }
    }

    fn on_list_key(&mut self, code: KeyCode) {
        let len = self.currencies.len();
        let old = if self.focus == Focus::From {
            self.from
        } else {
            self.to
        };
        let mut i = old;

        if !matches!(code, KeyCode::Char(_)) {
            self.search.clear();
        }
        match code {
            KeyCode::Up => i = i.saturating_sub(1),
            KeyCode::Down => i = (i + 1).min(len - 1),
            KeyCode::PageUp => i = i.saturating_sub(10),
            KeyCode::PageDown => i = (i + 10).min(len - 1),
            KeyCode::Home => i = 0,
            KeyCode::End => i = len - 1,
            KeyCode::Left => self.focus = Focus::From,
            KeyCode::Right => self.focus = Focus::To,
            KeyCode::Char(c) if c.is_ascii_alphabetic() => {
                let c = c.to_ascii_uppercase();
                if self.search.len() >= 3 {
                    self.search.clear();
                }
                self.search.push(c);
                let mut found = self.find_prefix();
                if found.is_none() {
                    self.search.clear();
                    self.search.push(c);
                    found = self.find_prefix();
                }
                if let Some(p) = found {
                    i = p;
                }
            }
            _ => {}
        }

        if i != old {
            if self.focus == Focus::From {
                self.from = i;
            } else {
                self.to = i;
            }
            self.schedule(250); // debounce
        }
    }

    fn find_prefix(&self) -> Option<usize> {
        self.currencies
            .iter()
            .position(|c| c.iso_code.starts_with(&self.search))
    }

    fn block(&self, title: impl Into<Line<'static>>, focus: Focus) -> Block<'static> {
        let style = if self.focus == focus {
            Style::new().cyan().bold()
        } else {
            Style::new()
        };
        Block::bordered().title(title).border_style(style)
    }

    fn items(&self) -> Vec<ListItem<'static>> {
        self.currencies
            .iter()
            .map(|c| ListItem::new(format!("{}  {}", c.iso_code, c.name)))
            .collect()
    }

    fn result_lines(&self) -> Vec<Line<'static>> {
        let (from, to) = (self.from_code(), self.to_code());
        let info = self.rate.as_ref().filter(|r| r.from == from && r.to == to);
        let mut lines: Vec<Line<'static>> = Vec::new();

        match (self.amount_value(), info) {
            (None, _) => lines.push(Line::from("Введите корректную сумму".yellow())),
            (Some(a), Some(r)) => {
                match a.checked_mul(r.rate) {
                    Some(v) => lines.push(Line::from(vec![
                        Span::raw(format!("{} {from} = ", fmt_money(a))),
                        Span::styled(
                            format!("{} {to}", fmt_money(v)),
                            Style::new().green().add_modifier(Modifier::BOLD),
                        ),
                    ])),
                    None => lines.push(Line::from("Слишком большое число".red())),
                }
                lines.push(Line::from(
                    format!(
                        "1 {from} = {} {to}  (курс на {})",
                        r.rate.normalize(),
                        r.date
                    )
                    .dark_gray(),
                ));
                if matches!(self.status, Status::Loading) {
                    lines.push(Line::from("обновление курса…".dark_gray()));
                }
            }
            (Some(_), None) => match &self.status {
                Status::Error(e) => lines.push(Line::from(format!("Ошибка: {e}").red())),
                _ => lines.push(Line::from("Загрузка курса…".yellow())),
            },
        }
        lines
    }

    fn draw(&mut self, f: &mut Frame) {
        let [amount_area, lists_area, result_area, help_area] = Layout::vertical([
            Constraint::Length(3),
            Constraint::Min(6),
            Constraint::Length(6),
            Constraint::Length(2),
        ])
        .areas(f.area());
        let [from_area, to_area] =
            Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)])
                .areas(lists_area);

        let amount = Paragraph::new(self.amount.as_str()).block(self.block("Сумма", Focus::Amount));
        f.render_widget(amount, amount_area);
        if self.focus == Focus::Amount {
            f.set_cursor_position((
                amount_area.x + 1 + self.amount.len() as u16,
                amount_area.y + 1,
            ));
        }

        self.from_state.select(Some(self.from));
        self.to_state.select(Some(self.to));
        let hl = Style::new().add_modifier(Modifier::REVERSED);

        let from_list = List::new(self.items())
            .block(self.block(format!("Из: {}", self.from_code()), Focus::From))
            .highlight_style(hl)
            .highlight_symbol("▶ ");
        f.render_stateful_widget(from_list, from_area, &mut self.from_state);

        let to_list = List::new(self.items())
            .block(self.block(format!("В: {}", self.to_code()), Focus::To))
            .highlight_style(hl)
            .highlight_symbol("▶ ");
        f.render_stateful_widget(to_list, to_area, &mut self.to_state);

        let result =
            Paragraph::new(self.result_lines()).block(Block::bordered().title("Результат"));
        f.render_widget(result, result_area);

        let help = Paragraph::new(
            "Tab/Shift+Tab — поле · ↑↓ PgUp/PgDn — выбор · буквы — поиск · Ctrl+R — поменять · Enter — обновить · Esc — выход",
        )
        .dark_gray()
        .wrap(Wrap { trim: true });
        f.render_widget(help, help_area);
    }
}
fn find_idx(list: &[Currency], code: &str) -> Result<usize> {
    let code = code.trim();
    list.iter()
        .position(|c| c.iso_code.eq_ignore_ascii_case(code))
        .with_context(|| format!("валюта «{code}» не поддерживается Frankfurter"))
}

async fn run(terminal: &mut DefaultTerminal, mut app: App, client: Client) -> Result<()> {
    let (tx, mut rx) = mpsc::unbounded_channel::<RateMsg>();

    while !app.quit {
        while let Ok(msg) = rx.try_recv() {
            app.on_rate(msg);
        }
        if app.fetch_due() {
            app.request_rate(&client, &tx);
        }

        terminal.draw(|f| app.draw(f))?;

        if event::poll(Duration::from_millis(50))? {
            if let Event::Key(key) = event::read()? {
                app.on_key(key);
            }
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    if cli.amount.is_sign_negative() {
        bail!("сумма не может быть отрицательной");
    }

    let client = Client::builder()
        .timeout(Duration::from_secs(10))
        .user_agent(concat!("fx-tui/", env!("CARGO_PKG_VERSION")))
        .build()?;

    let currencies = fetch_currencies(&client).await?;
    let from = find_idx(&currencies, &cli.from)?;
    let to = find_idx(&currencies, &cli.to)?;

    let app = App::new(currencies, cli.amount, from, to);

    let mut terminal = ratatui::init();
    let result = run(&mut terminal, app, client).await;
    ratatui::restore();
    result
}
