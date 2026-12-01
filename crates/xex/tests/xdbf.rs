//! The title's XDBF (SPA) resource in the real default.xex: achievements,
//! strings and icons. Game directory: env ITC_GAME, default
//! /home/deathedit/Desktop/itc-recomp/game (skipped when absent).

use std::path::PathBuf;
use xex::Xex;
use xex::xdbf::Xdbf;

fn xex_path() -> Option<PathBuf> {
    let dir = PathBuf::from(std::env::var("ITC_GAME").unwrap_or_else(|_| "/home/deathedit/Desktop/itc-recomp/game".into()));
    let p = dir.join("default.xex");
    if p.is_file() {
        Some(p)
    } else {
        eprintln!("skipping: no {}", p.display());
        None
    }
}

#[test]
fn achievements_from_the_real_xex() {
    let Some(path) = xex_path() else { return };
    let x = Xex::parse(&std::fs::read(path).unwrap()).unwrap();
    let res = x.resources();
    for r in &res {
        eprintln!("resource {} at {:08X}, {} bytes", r.name, r.address, r.size);
    }
    assert!(res.iter().any(|r| r.name == "555307EE"), "no resource named after the title id");
    let blob = x.xdbf().expect("no XDBF resource");
    let db = Xdbf::parse(blob).unwrap();
    for e in db.entries.iter().filter(|e| e.namespace != xex::xdbf::NS_IMAGE) {
        eprintln!("entry ns {} id {:X} +{:X} {} bytes", e.namespace, e.id, e.offset, e.length);
    }
    let list = db.achievement_infos().unwrap();
    let total: u32 = list.iter().map(|a| a.gamerscore as u32).sum();
    eprintln!("title: {:?}; {} achievements, {} gamerscore", db.title_name(), list.len(), total);
    for a in &list {
        eprintln!(
            "  {:3} {:3}G image {:08X} {}{} - {} / {}",
            a.id,
            a.gamerscore,
            a.image_id,
            a.name,
            if a.secret { " (secret)" } else { "" },
            a.unachieved,
            a.description
        );
    }
    assert!(!list.is_empty());
    assert!(list.iter().all(|a| !a.name.is_empty()));
    // A retail title's achievements add up to 1000 (or 200 for Arcade).
    assert!(total == 1000 || total == 200, "total gamerscore {total}");
    // Every achievement's icon is a PNG.
    for a in &list {
        let png = db.image(a.image_id as u64).unwrap_or_else(|| panic!("no image {:08X}", a.image_id));
        assert_eq!(&png[1..4], b"PNG");
    }
}
