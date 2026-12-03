//! Prints what the matcher sees and what a scan costs. Read-only.
use rustery_monitor::{model::*, win};
use std::time::Instant;

fn main() {
    let (me, rules) = (win::Me::current().unwrap(), win::installed_rules().unwrap());
    let scan = me.scan(&rules);
    for row in ROWS {
        println!("{}: {:?}", row.name(), Status::of(&scan, row));
    }
    println!("{scan:?}");
    let n = 200;
    let t = Instant::now();
    (0..n).for_each(|_| drop(win::snapshot()));
    println!("tool help {:?}", t.elapsed() / n);
    let t = Instant::now();
    (0..n).for_each(|_| drop(win::light_snapshot()));
    println!("light list {:?}", t.elapsed() / n);
    let t = Instant::now();
    (0..n).for_each(|_| drop(me.scan(&rules)));
    println!("full scan {:?}", t.elapsed() / n);
}
