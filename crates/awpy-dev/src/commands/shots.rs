use std::path::Path;

use anyhow::Result;
use colored::Colorize;

pub fn run(file: &Path, limit: Option<usize>, json: bool) -> Result<()> {
    let shots = super::open_demo(file)?.shots()?;
    super::print_rows(&shots, limit, json, "shots", print_table)
}

fn print_table(shown: &[awpy::Shot]) {
    println!(
        "{:<8} {:<16} {:<20} {:<7} {:<6} {}",
        "Tick".bold(),
        "Player".bold(),
        "Weapon".bold(),
        "Scoped".bold(),
        "Clip".bold(),
        "Inaccuracy".bold(),
    );
    println!("{}", "-".repeat(70));
    for s in shown {
        println!(
            "{:<8} {:<16} {:<20} {:<7} {:<6} {:.4}",
            s.tick,
            s.name.as_deref().unwrap_or("?"),
            s.weapon,
            s.scoped
                .map(|b| if b { "yes" } else { "no" })
                .unwrap_or("-"),
            s.num_bullets_remaining
                .map(|c| c.to_string())
                .unwrap_or_else(|| "-".into()),
            s.inaccuracy.unwrap_or(0.0),
        );
    }
}
