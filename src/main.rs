use std::collections::HashMap;
use std::fs;
use std::io::{self};
use std::path::Path;
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyCode, KeyEvent};
use crossterm::terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen};
use crossterm::ExecutableCommand;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Block, BorderType, Borders, Cell, Clear, Paragraph, Row, Table};
use ratatui::Terminal;

fn format_size(kb: u64) -> String {
    if kb >= 1_048_576 {
        format!("{:>7.1}G", kb as f64 / 1_048_576.0)
    } else if kb >= 1024 {
        format!("{:>7.1}M", kb as f64 / 1024.0)
    } else {
        format!("{:>7}K", kb)
    }
}

fn usage_color(ratio: f64) -> Color {
    let r = (ratio * 255.0).round().min(255.0) as u8;
    let g = ((1.0 - ratio) * 255.0).round().min(255.0) as u8;
    Color::Rgb(r, g, 0)
}

#[derive(Clone, Copy, PartialEq)]
enum SortBy {
    Uss,
    Pss,
    Rss,
}

#[derive(Clone, Copy, PartialEq)]
enum SortOrder {
    Asc,
    Desc,
}

#[derive(Clone, Copy, PartialEq)]
enum InputMode {
    Normal,
    Search,
    Filter,
}

struct GroupEntry {
    name: String,
    cmdline: String,
    count: usize,
    pids: Vec<u32>,
    uss: u64,
    pss: u64,
    rss: u64,
}

struct App {
    groups: Vec<GroupEntry>,
    displayed: Vec<usize>,
    selected: usize,
    offset: usize,
    sort_by: SortBy,
    sort_order: SortOrder,
    quit: bool,
    view_height: usize,
    total_uss: u64,
    total_pss: u64,
    total_rss: u64,
    max_uss: u64,
    max_pss: u64,
    max_rss: u64,
    input_mode: InputMode,
    query_buf: String,
    search_query: String,
    filter_query: String,
    show_properties: bool,
}

fn read_smaps_rollup(path: &Path) -> Option<(u64, u64, u64)> {
    let content = fs::read_to_string(path.join("smaps_rollup")).ok()?;
    let mut rss = 0u64;
    let mut pss = 0u64;
    let mut priv_clean = 0u64;
    let mut priv_dirty = 0u64;
    for line in content.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 2 {
            continue;
        }
        match parts[0] {
            "Rss:" => rss = parts[1].parse().ok()?,
            "Pss:" => pss = parts[1].parse().ok()?,
            "Private_Clean:" => priv_clean = parts[1].parse().ok()?,
            "Private_Dirty:" => priv_dirty = parts[1].parse().ok()?,
            _ => {}
        }
    }
    Some((priv_clean + priv_dirty, pss, rss))
}

fn read_status_rss(path: &Path) -> Option<u64> {
    let content = fs::read_to_string(path.join("status")).ok()?;
    for line in content.lines() {
        if line.starts_with("VmRSS:") {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 2 {
                return parts[1].parse().ok();
            }
        }
    }
    None
}

fn read_proc_memory(path: &Path) -> Option<(u64, u64, u64)> {
    read_smaps_rollup(path).or_else(|| {
        read_status_rss(path).map(|rss| (0, 0, rss))
    })
}

fn read_all_procs() -> Vec<(String, String, u64, u64, u64, u32)> {
    let mut procs = Vec::new();
    let dir = match fs::read_dir("/proc") {
        Ok(d) => d,
        Err(_) => return procs,
    };
    for entry in dir.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let pid_str = match path.file_name().and_then(|s| s.to_str()) {
            Some(s) => s,
            None => continue,
        };
        let pid = match pid_str.parse::<u32>() {
            Ok(p) => p,
            Err(_) => continue,
        };
        let comm = match fs::read_to_string(path.join("comm")) {
            Ok(s) => s.trim().to_string(),
            Err(_) => continue,
        };
        let cmdline_raw = match fs::read_to_string(path.join("cmdline")) {
            Ok(s) => s,
            Err(_) => String::new(),
        };
        let cmdline = cmdline_raw.replace('\0', " ").trim().to_string();
        if let Some(v) = read_proc_memory(&path) {
            procs.push((comm, cmdline, v.0, v.1, v.2, pid));
        }
    }
    procs
}

impl App {
    fn new() -> Self {
        let mut app = Self {
            groups: Vec::new(),
            displayed: Vec::new(),
            selected: 0,
            offset: 0,
            sort_by: SortBy::Pss,
            sort_order: SortOrder::Desc,
            quit: false,
            view_height: 0,
            total_uss: 0,
            total_pss: 0,
            total_rss: 0,
            max_uss: 0,
            max_pss: 0,
            max_rss: 0,
            input_mode: InputMode::Normal,
            query_buf: String::new(),
            search_query: String::new(),
            filter_query: String::new(),
            show_properties: false,
        };
        app.refresh();
        app
    }

    fn matches_query(text: &str, query: &str) -> bool {
        if query.is_empty() {
            return true;
        }
        text.to_lowercase().contains(&query.to_lowercase())
    }

    fn entry_matches(entry: &GroupEntry, query: &str) -> bool {
        Self::matches_query(&entry.name, query) || Self::matches_query(&entry.cmdline, query)
    }

    fn refresh(&mut self) {
        let procs = read_all_procs();
        type GroupData = (String, Vec<u32>, u64, u64, u64, usize);
        let mut groups: HashMap<String, GroupData> = HashMap::new();
        for (name, cmdline, uss, pss, rss, pid) in procs {
            let e = groups.entry(name).or_insert_with(|| (String::new(), Vec::new(), 0, 0, 0, 0));
            if e.0.is_empty() {
                e.0 = cmdline;
            }
            e.1.push(pid);
            e.2 += uss;
            e.3 += pss;
            e.4 += rss;
            e.5 += 1;
        }
        self.groups = groups
            .into_iter()
            .map(|(name, (cmdline, pids, uss, pss, rss, count))| GroupEntry {
                name,
                cmdline,
                pids,
                count,
                uss,
                pss,
                rss,
            })
            .collect();
        self.total_uss = self.groups.iter().map(|g| g.uss).sum();
        self.total_pss = self.groups.iter().map(|g| g.pss).sum();
        self.total_rss = self.groups.iter().map(|g| g.rss).sum();
        self.max_uss = self.groups.iter().map(|g| g.uss).max().unwrap_or(0);
        self.max_pss = self.groups.iter().map(|g| g.pss).max().unwrap_or(0);
        self.max_rss = self.groups.iter().map(|g| g.rss).max().unwrap_or(0);
        self.sort_data();
        self.rebuild_display();
    }

    fn sort_data(&mut self) {
        match (self.sort_by, self.sort_order) {
            (SortBy::Uss, SortOrder::Asc) => self.groups.sort_by(|a, b| a.uss.cmp(&b.uss)),
            (SortBy::Uss, SortOrder::Desc) => self.groups.sort_by(|a, b| b.uss.cmp(&a.uss)),
            (SortBy::Pss, SortOrder::Asc) => self.groups.sort_by(|a, b| a.pss.cmp(&b.pss)),
            (SortBy::Pss, SortOrder::Desc) => self.groups.sort_by(|a, b| b.pss.cmp(&a.pss)),
            (SortBy::Rss, SortOrder::Asc) => self.groups.sort_by(|a, b| a.rss.cmp(&b.rss)),
            (SortBy::Rss, SortOrder::Desc) => self.groups.sort_by(|a, b| b.rss.cmp(&a.rss)),
        }
    }

    fn rebuild_display(&mut self) {
        self.displayed = self
            .groups
            .iter()
            .enumerate()
            .filter(|(_, g)| {
                if self.filter_query.is_empty() {
                    return true;
                }
                Self::entry_matches(g, &self.filter_query)
            })
            .map(|(i, _)| i)
            .collect();

        if self.displayed.is_empty() {
            self.selected = 0;
            self.offset = 0;
        } else {
            self.selected = self.selected.min(self.displayed.len().saturating_sub(1));
            let max_off = self.displayed.len().saturating_sub(self.view_height);
            self.offset = self.offset.min(max_off);
        }
    }

    fn toggle_sort(&mut self, by: SortBy) {
        if self.sort_by == by {
            self.sort_order = match self.sort_order {
                SortOrder::Asc => SortOrder::Desc,
                SortOrder::Desc => SortOrder::Asc,
            };
        } else {
            self.sort_by = by;
            self.sort_order = SortOrder::Desc;
        }
        self.sort_data();
        self.rebuild_display();
    }

    fn list_len(&self) -> usize {
        self.displayed.len()
    }

    fn move_up(&mut self) {
        if self.selected == 0 {
            self.go_bottom();
            return;
        }
        self.selected -= 1;
        if self.selected < self.offset + 3 && self.offset > 0 {
            self.offset -= 1;
        }
    }

    fn move_down(&mut self) {
        if self.selected + 1 >= self.list_len() {
            if self.list_len() > 0 {
                self.go_top();
            }
            return;
        }
        self.selected += 1;
        if self.view_height <= 3 {
            return;
        }
        let bottom_edge = self.offset + self.view_height - 3;
        if self.selected >= bottom_edge && self.offset + self.view_height < self.list_len() {
            self.offset += 1;
        }
    }

    fn page_up(&mut self) {
        let jump = self.view_height.saturating_sub(3).max(1);
        self.selected = self.selected.saturating_sub(jump);
        if self.selected < self.offset {
            self.offset = self.selected;
        }
    }

    fn page_down(&mut self) {
        let jump = self.view_height.saturating_sub(3).max(1);
        let max_sel = self.list_len().saturating_sub(1);
        self.selected = (self.selected + jump).min(max_sel);
        let max_off = self.list_len().saturating_sub(self.view_height);
        if self.selected >= self.offset + self.view_height {
            let new_offset = (self.selected + 3).saturating_sub(self.view_height);
            self.offset = new_offset.min(max_off);
        }
    }

    fn go_top(&mut self) {
        self.selected = 0;
        self.offset = 0;
    }

    fn go_bottom(&mut self) {
        self.selected = self.list_len().saturating_sub(1);
        let max_off = self.list_len().saturating_sub(self.view_height);
        self.offset = max_off;
    }

    fn kill_selected(&mut self) {
        if self.displayed.is_empty() {
            return;
        }
        let idx = self.displayed[self.selected];
        let entry = &self.groups[idx];
        for &pid in &entry.pids {
            let _ = std::process::Command::new("kill")
                .args(["-15", &pid.to_string()])
                .output();
        }
        self.refresh();
    }

    fn handle_key(&mut self, key: KeyEvent) {
        if self.show_properties {
            match key.code {
                KeyCode::Tab | KeyCode::Esc => self.show_properties = false,
                _ => {}
            }
            return;
        }
        match self.input_mode {
            InputMode::Search => match key.code {
                KeyCode::Enter => {
                    self.search_query.clone_from(&self.query_buf);
                    self.input_mode = InputMode::Normal;
                }
                KeyCode::Esc => {
                    self.query_buf.clear();
                    self.search_query.clear();
                    self.input_mode = InputMode::Normal;
                }
                KeyCode::Backspace => {
                    self.query_buf.pop();
                    self.search_query.clone_from(&self.query_buf);
                }
                KeyCode::Char(c) => {
                    self.query_buf.push(c);
                    self.search_query.clone_from(&self.query_buf);
                }
                _ => {}
            },
            InputMode::Filter => match key.code {
                KeyCode::Enter => {
                    self.filter_query.clone_from(&self.query_buf);
                    self.input_mode = InputMode::Normal;
                    self.rebuild_display();
                }
                KeyCode::Esc => {
                    self.query_buf.clear();
                    self.filter_query.clear();
                    self.input_mode = InputMode::Normal;
                    self.rebuild_display();
                }
                KeyCode::Backspace => {
                    self.query_buf.pop();
                    self.filter_query.clone_from(&self.query_buf);
                    self.rebuild_display();
                }
                KeyCode::Char(c) => {
                    self.query_buf.push(c);
                    self.filter_query.clone_from(&self.query_buf);
                    self.rebuild_display();
                }
                _ => {}
            },
            InputMode::Normal => match key.code {
                KeyCode::Char('q') | KeyCode::Esc => self.quit = true,
                KeyCode::Char('j') | KeyCode::Down => self.move_down(),
                KeyCode::Char('k') | KeyCode::Up => self.move_up(),
                KeyCode::Char('h') | KeyCode::PageUp => self.page_up(),
                KeyCode::Char('l') | KeyCode::PageDown => self.page_down(),
                KeyCode::Char('u') => self.toggle_sort(SortBy::Uss),
                KeyCode::Char('p') => self.toggle_sort(SortBy::Pss),
                KeyCode::Char('r') => self.toggle_sort(SortBy::Rss),
                KeyCode::Char('g') => self.go_top(),
                KeyCode::Char('G') => self.go_bottom(),
                KeyCode::Char('/') => {
                    self.input_mode = InputMode::Search;
                    self.query_buf.clone_from(&self.search_query);
                }
                KeyCode::Char('f') => {
                    self.input_mode = InputMode::Filter;
                    self.query_buf.clone_from(&self.filter_query);
                }
                KeyCode::Char('x') => self.kill_selected(),
                KeyCode::Tab if !self.displayed.is_empty() => {
                    self.show_properties = !self.show_properties;
                }
                _ => {}
            },
        }
    }

    fn render(&mut self, frame: &mut ratatui::Frame) {
        let area = frame.area();
        let chunks = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).split(area);
        let table_area = chunks[0];
        let footer_area = chunks[1];

        self.view_height = (table_area.height as usize).saturating_sub(3);

        if self.view_height >= self.list_len() {
            self.offset = 0;
        } else if self.offset + self.view_height > self.list_len() {
            self.offset = self.list_len().saturating_sub(self.view_height);
        }

        let wide = area.width >= 80;

        let sort_ind = |by: SortBy| -> &'static str {
            if self.sort_by == by {
                match self.sort_order {
                    SortOrder::Asc => " \u{2191}",
                    SortOrder::Desc => " \u{2193}",
                }
            } else {
                "  "
            }
        };

        let header_cells = {
            let mut cells = vec![
                Cell::from("Process").style(Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
            ];
            if wide {
                cells.push(Cell::from("Command").style(Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)));
            }
            cells.push(Cell::from(format!("USS{}", sort_ind(SortBy::Uss)))
                .style(Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)));
            cells.push(Cell::from(format!("PSS{}", sort_ind(SortBy::Pss)))
                .style(Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)));
            cells.push(Cell::from(format!("RSS{}", sort_ind(SortBy::Rss)))
                .style(Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)));
            cells
        };

        let header = Row::new(header_cells)
            .style(Style::default().bg(Color::Indexed(235)))
            .height(1);

        let visible_indices: Vec<usize> = self
            .displayed
            .iter()
            .skip(self.offset)
            .take(self.view_height)
            .copied()
            .collect();

        let rows: Vec<Row> = visible_indices
            .iter()
            .enumerate()
            .map(|(i, &group_idx)| {
                let entry = &self.groups[group_idx];
                let idx = self.offset + i;
                let selected = idx == self.selected;
                let is_highlighted = (!self.search_query.is_empty()
                    && App::entry_matches(entry, &self.search_query))
                    || (!self.filter_query.is_empty()
                        && App::entry_matches(entry, &self.filter_query));

                let c = |val: u64, max: u64| -> Color {
                    if max == 0 {
                        return Color::Green;
                    }
                    usage_color(val as f64 / max as f64)
                };

                let name = if entry.count > 1 {
                    format!("{} ({})", entry.name, entry.count)
                } else {
                    entry.name.clone()
                };

                let cmd = if entry.cmdline.len() > 40 {
                    format!("{}...", &entry.cmdline[..37])
                } else {
                    entry.cmdline.clone()
                };

                let uss_color = c(entry.uss, self.max_uss);
                let pss_color = c(entry.pss, self.max_pss);
                let rss_color = c(entry.rss, self.max_rss);

                let uss_cell = if is_highlighted && !selected {
                    Cell::from(format_size(entry.uss))
                        .style(Style::default().fg(uss_color).add_modifier(Modifier::BOLD))
                } else {
                    Cell::from(format_size(entry.uss)).style(Style::default().fg(uss_color))
                };

                let pss_cell = if is_highlighted && !selected {
                    Cell::from(format_size(entry.pss))
                        .style(Style::default().fg(pss_color).add_modifier(Modifier::BOLD))
                } else {
                    Cell::from(format_size(entry.pss)).style(Style::default().fg(pss_color))
                };

                let rss_cell = if is_highlighted && !selected {
                    Cell::from(format_size(entry.rss))
                        .style(Style::default().fg(rss_color).add_modifier(Modifier::BOLD))
                } else {
                    Cell::from(format_size(entry.rss)).style(Style::default().fg(rss_color))
                };

                let name_style = if is_highlighted && !selected {
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD)
                } else if selected {
                    Style::default().add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };

                let cmd_style = if is_highlighted && !selected {
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD)
                } else if selected {
                    Style::default().add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };

                let cells = {
                    let mut c = vec![Cell::from(name).style(name_style)];
                    if wide {
                        c.push(Cell::from(cmd).style(cmd_style));
                    }
                    c.push(uss_cell);
                    c.push(pss_cell);
                    c.push(rss_cell);
                    c
                };

                let mut row = Row::new(cells).height(1);
                if selected {
                    row = row.style(Style::default().bg(Color::Indexed(238)));
                } else if is_highlighted && !self.filter_query.is_empty() {
                    row = row.style(Style::default().bg(Color::Indexed(234)));
                }
                row
            })
            .collect();

        let active_suffix = if !self.filter_query.is_empty() {
            format!(" | filter: \"{}\"", self.filter_query)
        } else if !self.search_query.is_empty() {
            format!(" | search: \"{}\"", self.search_query)
        } else {
            String::new()
        };

        let title = format!(
            " MemUsage{}  USS:{}  PSS:{}  RSS:{}  ",
            active_suffix,
            format_size(self.total_uss),
            format_size(self.total_pss),
            format_size(self.total_rss)
        );

        let block = Block::default()
            .title(title)
            .title_style(
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Color::Blue));

        let widths: Vec<Constraint> = {
            let mut w = vec![Constraint::Length(24)];
            if wide {
                w.push(Constraint::Min(20));
            }
            w.push(Constraint::Length(10));
            w.push(Constraint::Length(10));
            w.push(Constraint::Length(10));
            w
        };
        let table = Table::new(rows, widths).header(header).block(block);
        frame.render_widget(table, table_area);

        if self.show_properties && !self.displayed.is_empty() {
            let idx = self.displayed[self.selected];
            let entry = &self.groups[idx];

            let pids_str = entry
                .pids
                .iter()
                .map(|p| p.to_string())
                .collect::<Vec<_>>()
                .join(", ");

            let lines = vec![
                Line::from(format!(" Process:  {}", if entry.count > 1 {
                    format!("{} ({})", entry.name, entry.count)
                } else {
                    entry.name.clone()
                })),
                Line::from(format!(" Command:  {}", entry.cmdline)),
                Line::from(format!(" PIDs:     {}", pids_str)),
                Line::from(String::new()),
                Line::from(format!(" USS:      {}", format_size(entry.uss))),
                Line::from(format!(" PSS:      {}", format_size(entry.pss))),
                Line::from(format!(" RSS:      {}", format_size(entry.rss))),
                Line::from(String::new()),
                Line::from(" Tab/Esc: close").style(Style::default().fg(Color::DarkGray)),
            ];

            let prop_block = Block::default()
                .title(" Properties ")
                .title_style(Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD))
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(Color::Blue));

            let prop_area = centered_rect(66, 50, area);
            frame.render_widget(Clear, prop_area);
            frame.render_widget(prop_block, prop_area);

            let inner = Rect {
                x: prop_area.x + 1,
                y: prop_area.y + 1,
                width: prop_area.width.saturating_sub(2),
                height: prop_area.height.saturating_sub(2),
            };
            let prop_para = Paragraph::new(lines).style(Style::default().fg(Color::White));
            frame.render_widget(prop_para, inner);
        }

        let footer_text = match self.input_mode {
            InputMode::Search => {
                format!("/{}_", self.query_buf)
            }
            InputMode::Filter => {
                format!("f: {}_", self.query_buf)
            }
            InputMode::Normal => {
                let n = self.list_len();
                let total = self.groups.len();
                let count = if n != total {
                    format!(" {}/{} procs ", n, total)
                } else {
                    format!(" {} procs ", n)
                };
                format!(
                    "{} | j\u{2193} k\u{2191} h/l pg | u:USS p:PSS r:RSS | /:search f:filter | g:top G:bottom | x:kill Tab:props | q:quit ",
                    count
                )
            }
        };
        let footer = Paragraph::new(Line::from(footer_text))
            .style(Style::default().fg(Color::DarkGray));
        frame.render_widget(footer, footer_area);
    }
}

fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    let popup = Layout::vertical([
        Constraint::Length((area.height * (100 - percent_y)) / 200),
        Constraint::Length((area.height * percent_y) / 100),
        Constraint::Length((area.height * (100 - percent_y)) / 200),
    ])
    .split(area);
    Layout::horizontal([
        Constraint::Length((area.width * (100 - percent_x)) / 200),
        Constraint::Length((area.width * percent_x) / 100),
        Constraint::Length((area.width * (100 - percent_x)) / 200),
    ])
    .split(popup[1])[1]
}

fn main() -> io::Result<()> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    stdout.execute(EnterAlternateScreen)?;
    stdout.execute(crossterm::cursor::Hide)?;
    let backend = ratatui::backend::CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    let mut app = App::new();
    let mut last_refresh = Instant::now();

    loop {
        terminal.draw(|f| app.render(f))?;

        let timeout = Duration::from_millis(500);
        if event::poll(timeout)? {
            if let Event::Key(key) = event::read()? {
                app.handle_key(key);
            }
        }

        if last_refresh.elapsed() >= Duration::from_secs(2) {
            app.refresh();
            last_refresh = Instant::now();
        }

        if app.quit {
            break;
        }
    }

    terminal.backend_mut().execute(LeaveAlternateScreen)?;
    terminal.backend_mut().execute(crossterm::cursor::Show)?;
    disable_raw_mode()?;
    Ok(())
}
