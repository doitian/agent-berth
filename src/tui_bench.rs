//! Timings against the live environment: `cargo test --release tui::bench -- --ignored --nocapture`.
use super::*;

fn stats(label: &str, samples: &mut [Duration]) {
    if samples.is_empty() {
        println!("{label:<34} (no samples)");
        return;
    }
    samples.sort();
    let total: Duration = samples.iter().sum();
    let mean = total / samples.len() as u32;
    let p50 = samples[samples.len() / 2];
    let max = samples[samples.len() - 1];
    println!(
        "{label:<34} n={:<4} mean={mean:>10.2?} p50={p50:>10.2?} max={max:>10.2?}",
        samples.len()
    );
}

fn walk(app: &mut App, label: &str) {
    let len = app.filtered().len();
    let mut samples = Vec::new();
    app.selected = 0;
    for delta in [1, -1] {
        for _ in 0..len {
            let start = Instant::now();
            app.move_by(delta);
            samples.push(start.elapsed());
        }
    }
    stats(label, &mut samples);
}

#[test]
#[ignore]
fn live_selection_timings() {
    let ctx = Context::from_env().unwrap();
    let start = Instant::now();
    let panes = host::list_panes();
    println!(
        "host::list_panes ({} panes): {:?}",
        panes.len(),
        start.elapsed()
    );

    for (label, resumable) in [("active", false), ("resumable", true)] {
        let start = Instant::now();
        let sessions = db::query_sessions(&ctx, resumable, None).unwrap();
        println!(
            "\n[{label}] {} sessions, query {:?}",
            sessions.len(),
            start.elapsed()
        );
        let mut app = App::new(&ctx);
        app.view = if resumable {
            View::Resumable
        } else {
            View::Active
        };

        let refreshed = || Refreshed {
            sessions: sessions.clone(),
            panes: panes.clone(),
            processes: process::Table::snapshot(),
            branches: HashMap::new(),
        };
        let input = refreshed();
        let start = Instant::now();
        app.apply_refresh(input);
        println!("apply_refresh (UI thread, every 1s): {:?}", start.elapsed());
        let mut samples = Vec::new();
        for _ in 0..5 {
            let input = refreshed();
            let start = Instant::now();
            app.apply_refresh(input);
            samples.push(start.elapsed());
        }
        stats("apply_refresh repeated", &mut samples);

        walk(&mut app, "move_by(1) cold (UI thread)");
        walk(&mut app, "move_by(1) warm (UI thread)");

        let mut reads = Vec::new();
        let mut renders = Vec::new();
        let mut sizes = Vec::new();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(200, 50)).unwrap();
        app.selected = 0;
        app.update_selection();
        for index in 0..app.filtered().len() {
            app.selected = index;
            app.update_selection();
            if let Some(source) = app.selected_transcript.clone() {
                let mut reader = transcript::Reader::default();
                let start = Instant::now();
                let content = reader.preview(&source, transcript::Style::conversation(false));
                reads.push(start.elapsed());
                sizes.push(content.len());
                app.preview = Some(content);
            } else if let Some(pane) = app.selected_pane.clone().filter(|_| app.pane_shows_session)
            {
                let start = Instant::now();
                let content = host::capture(&pane.id).unwrap_or_default();
                reads.push(start.elapsed());
                sizes.push(content.len());
                app.preview = Some(content);
            }
            let start = Instant::now();
            terminal.draw(|frame| render(frame, &app)).unwrap();
            renders.push(start.elapsed());
        }
        stats("preview fetch (worker thread)", &mut reads);
        stats("render frame 200x50 (UI thread)", &mut renders);
        if let Some(max) = sizes.iter().max() {
            println!("largest preview: {max} bytes");
        }
    }

    let mut samples = Vec::new();
    for _ in 0..10 {
        let start = Instant::now();
        let _ = process::ancestors(std::process::id());
        samples.push(start.elapsed());
    }
    println!();
    stats("process::ancestors (ps spawn)", &mut samples);
}

#[test]
#[ignore]
fn live_selection_breakdown() {
    let ctx = Context::from_env().unwrap();
    let panes = host::list_panes();
    let sessions = db::query_sessions(&ctx, false, None).unwrap();
    for session in &sessions {
        let start = Instant::now();
        let processes = process::Table::snapshot();
        let t_snapshot = start.elapsed();
        let start = Instant::now();
        let resolved = resolve_session_pane(&panes, session, std::process::id(), &processes)
            .map(|resolved| (resolved.pane.clone(), resolved.own_content));
        let t_resolve = start.elapsed();
        let start = Instant::now();
        let (pane, own_content) = resolved.clone().unzip();
        let hub = hubs::located(session, pane, own_content.unwrap_or(false));
        let t_hub = start.elapsed();
        let start = Instant::now();
        let preview = providers::preview(&ctx, hub.as_ref(), session);
        let t_preview = start.elapsed();
        println!(
            "{:<9} pid={:<6?} pane_pid={:<6?} tabbed={:<5} cmd={:<12} snapshot(worker)={t_snapshot:>9.2?} resolve={t_resolve:>9.2?} hub={t_hub:>9.2?} preview={t_preview:>9.2?} pane={:?} kind={}",
            session.provider,
            session.pid,
            session.pane_pid,
            session.tabbed,
            session.cmdline.first().map(String::as_str).unwrap_or("-"),
            resolved.as_ref().map(|(pane, own)| (&pane.id, *own)),
            match preview {
                Some(Preview::Pane(_)) => "pane",
                Some(Preview::Log(_)) => "log",
                None => "none",
            }
        );
    }
}

#[test]
#[ignore]
fn live_attach_timings() {
    let ctx = Context::from_env().unwrap();
    let panes = host::list_panes();
    let sessions = db::query_sessions(&ctx, false, None).unwrap();
    let mut app = App::new(&ctx);
    app.apply_refresh(Refreshed {
        sessions,
        panes,
        processes: process::Table::snapshot(),
        branches: HashMap::new(),
    });
    let mut samples = Vec::new();
    for index in 0..app.filtered().len() {
        app.selected = index;
        app.update_selection();
        let start = Instant::now();
        let hosted = match app.attach_selected() {
            Effect::Focus { session, hub } => hub.focus_in_foreground(&session),
            _ => false,
        };
        let elapsed = start.elapsed();
        let pid = app.selected_session().and_then(|session| session.pid);
        println!("attach {index}: pid={pid:?} {elapsed:>9.2?} foreground={hosted}");
        samples.push(elapsed);
    }
    stats("attach_selected+focus_in_foreground", &mut samples);
}
