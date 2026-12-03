use anyhow::Result;
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    prelude::*,
    widgets::{Block, Borders, Paragraph, List, ListItem},
};
use std::{io, time::Duration};
use tokio::sync::mpsc;

/// UI Event
pub enum UiEvent {
    Log(String),
    UpdateGas(u128),
    UpdateEstimatedProfit(f64),
    UpdateRealizedProfit(f64),
    UpdateExecutableCandidates(u64),
    UpdateSimulationPassRate(Option<f64>),
    UpdateStrategies(Vec<String>),
}

/// App State
pub struct App {
    pub running: bool,
    pub logs: Vec<String>,
    pub gas_price: Option<u128>,
    pub estimated_profit_usd: Option<f64>,
    pub realized_profit_usd: Option<f64>,
    pub executable_candidates: Option<u64>,
    pub simulation_pass_rate: Option<f64>,
    pub active_strategies: Vec<String>,
}

impl App {
    pub fn new() -> Self {
        Self {
            running: true,
            logs: Vec::new(),
            gas_price: None,
            estimated_profit_usd: None,
            realized_profit_usd: None,
            executable_candidates: None,
            simulation_pass_rate: None,
            active_strategies: Vec::new(),
        }
    }

    pub fn on_log(&mut self, log: String) {
        self.logs.push(log);
        if self.logs.len() > 50 {
            self.logs.remove(0);
        }
    }

    pub fn on_gas(&mut self, gas: u128) {
        self.gas_price = Some(gas);
    }

    pub fn on_estimated_profit(&mut self, profit: f64) {
        if profit.is_finite() {
            self.estimated_profit_usd = Some(profit);
        }
    }

    pub fn on_realized_profit(&mut self, profit: f64) {
        if profit.is_finite() {
            self.realized_profit_usd = Some(profit);
        }
    }

    pub fn on_simulation_pass_rate(&mut self, rate: Option<f64>) {
        self.simulation_pass_rate = rate.filter(|value| value.is_finite() && (0.0..=1.0).contains(value));
    }
}

pub async fn run_tui(mut rx: mpsc::Receiver<UiEvent>) -> Result<()> {
    // Setup terminal
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut app = App::new();
    let tick_rate = Duration::from_millis(250);
    let mut last_tick = std::time::Instant::now();

    loop {
        terminal.draw(|f| ui(f, &app))?;

        let timeout = tick_rate
            .checked_sub(last_tick.elapsed())
            .unwrap_or_else(|| Duration::from_secs(0));

        if crossterm::event::poll(timeout)? {
            if let Event::Key(key) = event::read()? {
                if key.kind == KeyEventKind::Press {
                    match key.code {
                        KeyCode::Char('q') => {
                            app.running = false;
                            break;
                        }
                        _ => {}
                    }
                }
            }
        }

        if last_tick.elapsed() >= tick_rate {
            // Check for internal events
            while let Ok(event) = rx.try_recv() {
                match event {
                    UiEvent::Log(msg) => app.on_log(msg),
                    UiEvent::UpdateGas(gas) => app.on_gas(gas),
                    UiEvent::UpdateEstimatedProfit(p) => app.on_estimated_profit(p),
                    UiEvent::UpdateRealizedProfit(p) => app.on_realized_profit(p),
                    UiEvent::UpdateExecutableCandidates(count) => app.executable_candidates = Some(count),
                    UiEvent::UpdateSimulationPassRate(rate) => app.on_simulation_pass_rate(rate),
                    UiEvent::UpdateStrategies(strategies) => app.active_strategies = strategies,
                }
            }
            last_tick = std::time::Instant::now();
        }
    }

    // Restore terminal
    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen
    )?;
    terminal.show_cursor()?;

    Ok(())
}

fn ui(f: &mut Frame, app: &App) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3), // Header
            Constraint::Min(1),    // Main content
            Constraint::Length(3), // Footer
        ])
        .split(f.area());

    // Header
    let title = Paragraph::new("Ξ  MEV BOT MEV BOT - GT3 RS EDITION Ξ")
        .style(Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD))
        .alignment(Alignment::Center)
        .block(Block::default().borders(Borders::ALL));
    f.render_widget(title, chunks[0]);

    // Main Content (Split into Stats and Logs)
    let main_chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(30), // Stats
            Constraint::Percentage(70), // Logs
        ])
        .split(chunks[1]);

    // Stats Panel
    let pass_rate = app
        .simulation_pass_rate
        .map(|rate| format!("{:.1}%", rate * 100.0))
        .unwrap_or_else(|| "—".to_string());
    let realized_color = if app.realized_profit_usd.unwrap_or_default() > 0.0 {
        Color::Green
    } else if app.realized_profit_usd.unwrap_or_default() < 0.0 {
        Color::Red
    } else {
        Color::Gray
    };
    let stats_text = vec![
        Line::from(vec![
            Span::raw("Estimated PnL: "),
            Span::styled(
                app.estimated_profit_usd
                    .map(|value| format!("${value:.2}"))
                    .unwrap_or_else(|| "—".to_string()),
                Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(vec![
            Span::raw("Realized PnL:  "),
            Span::styled(
                app.realized_profit_usd
                    .map(|value| format!("${value:.2} (receipt)"))
                    .unwrap_or_else(|| "— (receipt)".to_string()),
                Style::default().fg(realized_color).add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(""),
        Line::from(vec![
            Span::raw("⛽ Gas Price: "),
            Span::styled(
                app.gas_price
                    .map(|gas| format!("{} gwei", gas / 1_000_000_000))
                    .unwrap_or_else(|| "—".to_string()),
                Style::default().fg(Color::Cyan),
            ),
        ]),
        Line::from(""),
        Line::from("🚀 Active Strategies:"),
    ];
    
    let mut stats_lines = stats_text;
    stats_lines.push(Line::from(format!(
        "Executable Candidates: {}",
        app.executable_candidates
            .map(|count| count.to_string())
            .unwrap_or_else(|| "—".to_string())
    )));
    stats_lines.push(Line::from(format!("Simulation Pass Rate: {}", pass_rate)));
    if app.active_strategies.is_empty() {
        stats_lines.push(Line::from("  (runtime registration not reported)"));
    } else {
        for strategy in &app.active_strategies {
            stats_lines.push(Line::from(format!("  • {}", strategy)));
        }
    }

    let stats = Paragraph::new(stats_lines)
        .block(Block::default().title(" Dashboard ").borders(Borders::ALL));
    f.render_widget(stats, main_chunks[0]);

    // Logs Panel
    let logs: Vec<ListItem> = app.logs
        .iter()
        .rev()
        .map(|log| {
            let style = if log.contains("ERROR") {
                Style::default().fg(Color::Red)
            } else if log.contains("PROFIT") {
                Style::default().fg(Color::Green)
            } else if log.contains("WARN") {
                Style::default().fg(Color::Yellow)
            } else {
                Style::default().fg(Color::Gray)
            };
            ListItem::new(Line::from(Span::styled(log, style)))
        })
        .collect();

    let logs_list = List::new(logs)
        .block(Block::default().title(" Live Logs ").borders(Borders::ALL))
        .highlight_style(Style::default().add_modifier(Modifier::BOLD));
    f.render_widget(logs_list, main_chunks[1]);

    // Footer
    let footer = Paragraph::new("Press 'q' to exit | PnL values appear only when reported by the runtime")
        .style(Style::default().fg(Color::White))
        .alignment(Alignment::Center)
        .block(Block::default().borders(Borders::ALL));
    f.render_widget(footer, chunks[2]);
}
