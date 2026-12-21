use super::*;

const PER_FEED: usize = 10_000;
const URL: &str = "https://example.org/a";

fn library(dir: &Path) -> Rss {
    let rss = Rss::load(dir);
    let mut d = rss.data.lock();
    for (id, folder) in [("a", "TV"), ("b", r"TV\HD"), ("c", "Films")] {
        d.feeds.push(Feed {
            id: id.into(),
            url: format!("https://example.org/{id}"),
            name: None,
            title: None,
            enabled: true,
            last_unix: None,
            error: None,
            folder: folder.into(),
            fails: 0,
        });
        d.folders.push(folder.into());
    }
    d.options.max_articles = PER_FEED as u32;
    d.rules.push(Rule {
        id: "rule".into(),
        name: "Series".into(),
        enabled: true,
        feeds: vec!["a".into()],
        syntax: RULE_SYNTAX,
        ..Default::default()
    });
    // Interleaved feeds, ties in dates and both read states. A rollback must keep the order.
    for n in 0..PER_FEED {
        for id in ["a", "b", "c"] {
            let key = format!("{id}-{n:05}");
            d.items.push(Item {
                id: item_id(id, &key),
                feed_id: id.into(),
                title: format!("Series {key} 1080p WEB-DL with a long episode title"),
                link: format!("https://example.org/download/{key}.torrent"),
                size: Some(1_234_567),
                pub_unix: Some(n as u64),
                seen_unix: n as u64,
                info_url: Some(format!("https://example.org/episodes/{key}")),
                links: vec![format!("https://example.org/alternate/{key}.torrent")],
                page_link: false,
                read: n % 2 == 0,
            });
        }
    }
    drop(d);
    rss
}

fn mark_tv() -> FeedOp {
    FeedOp::MarkRead {
        item: None,
        feed: None,
        folder: Some("TV".into()),
    }
}

#[test]
fn failed_bulk_edits_keep_articles_order_marks_and_rule_scope() {
    let dir = tempfile::tempdir().unwrap();
    let rss = library(dir.path());
    std::fs::create_dir(&rss.file).unwrap();
    let changes = rss.changed.subscribe();
    let snapshot = || serde_json::to_vec(&*rss.data.lock()).unwrap();
    let before = snapshot();
    assert!(rss.feed_op(mark_tv()).is_err());
    assert!(rss.feed_op(FeedOp::RemoveFolder("TV".into())).is_err());
    assert!(rss.remove_feed("a").is_err());
    assert_eq!(rss.rules()[0].feeds, ["a"]);
    assert!(snapshot() == before);
    assert!(!changes.has_changed().unwrap());
}

/// Run alone with --ignored --nocapture. Includes serialization, validation of the old
/// generation, backup and disk flushes, with no network or user profile involved.
#[test]
#[ignore = "large RSS edit timings with real disk writes"]
fn measure_bulk_edits() {
    let dir = tempfile::tempdir().unwrap();
    let rss = library(dir.path());
    files::save(&rss.file, &*rss.data.lock()).unwrap();
    eprintln!(
        "articles={} bytes={}",
        3 * PER_FEED,
        rss.file.metadata().unwrap().len()
    );
    let time = |name: &str, edit: &dyn Fn()| {
        let start = std::time::Instant::now();
        edit();
        eprintln!("{name} elapsed={:?}", start.elapsed());
    };
    time("folder", &|| {
        rss.feed_op(FeedOp::RenameFolder {
            path: "Films".into(),
            name: "Movies".into(),
        })
        .unwrap()
    });
    time("read", &|| rss.feed_op(mark_tv()).unwrap());
    time("add", &|| {
        rss.add_feed("https://example.org/d", None).unwrap();
    });
    time("remove", &|| rss.remove_feed("a").unwrap());
    let previous: Data = files::load(&rss.file.with_extension("json.bak"));
    assert_eq!(previous.items.len(), 3 * PER_FEED);
    assert_eq!(previous.rules[0].feeds, ["a"]);
    let saved = Rss::load(dir.path());
    assert_eq!(saved.rules()[0].feeds, [URL]);
    assert_eq!(saved.folders(), ["TV", r"TV\HD", "Movies"]);
    assert_eq!(saved.feeds().len(), 3);
    assert_eq!(saved.feeds()[0].unread, 0);
    assert_eq!(saved.feeds()[1].unread, PER_FEED / 2);
    assert_eq!(saved.data.lock().items.len(), 2 * PER_FEED);
}
