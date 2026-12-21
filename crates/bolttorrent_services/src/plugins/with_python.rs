//! Plugins run for real through BoltTorrent's runner, with the Python installed on this computer
//! (skipped with a note when there is none). The "sites" are a server on 127.0.0.1.

use std::time::{Duration, Instant};

use super::*;
use crate::testserver::{Reply, serve};

/// Searches the test server, prints through novaprinter, downloads its results itself.
const FAKE_ONE: &str = r#"#VERSION: 1.2
# AUTHORS: test
import os
import tempfile
from helpers import retrieve_url, htmlentitydecode
from novaprinter import prettyPrinter, anySizeToBytes

class fakeone(object):
    url = 'BASE'
    name = 'Fake One'
    supported_categories = {'all': '0', 'movies': '6'}

    def search(self, what, cat='all'):
        page = retrieve_url(self.url + '/list?q=' + what + '&c=' + self.supported_categories[cat])
        for line in page.splitlines():
            name, size, seeds = line.split(';')
            prettyPrinter({
                'link': self.url + '/get/' + seeds,
                'name': htmlentitydecode(name),
                'size': size,
                'seeds': seeds,
                'leech': 1,
                'engine_url': self.url,
                'desc_link': self.url + '/info/' + seeds,
                'pub_date': 1700000000,
            })

    def download_torrent(self, info):
        fd, path = tempfile.mkstemp(suffix='.torrent', dir=os.environ['BOLTTORRENT_PLUGIN_TMP'])
        with os.fdopen(fd, 'w') as f:
            f.write('own:' + info)
        print(path + ' ' + info)
"#;

/// No download_torrent: helpers.download_file fetches its links.
const FAKE_TWO: &str = r#"#VERSION: 0.9
from novaprinter import prettyPrinter

class faketwo:
    url = 'BASE'
    name = 'Fake Two'
    supported_categories = {'all': '', 'software': 's'}

    def search(self, what, cat='all'):
        prettyPrinter({'link': 'magnet:?xt=urn:btih:aa', 'name': 'two ' + what, 'size': -1,
                       'seeds': -1, 'leech': -1, 'engine_url': self.url, 'desc_link': -1})
"#;

const SLOW: &str = r#"import time
class slowone:
    url = 'https://slow'
    name = 'Slow'
    supported_categories = {'all': ''}
    def search(self, what, cat='all'):
        time.sleep(60)
"#;

const BROKEN: &str = r#"#VERSION: 1
class broken:
    url = 'https://b'
    name = 'Broken'
    supported_categories = {'all': ''}
    def search(self, what, cat='all'):
        raise ValueError('the site changed its pages')
"#;

fn python_here() -> bool {
    match python::detect("") {
        python::Detected::Ok(_) => true,
        d => {
            eprintln!("No usable Python on this computer ({d:?}): the plugin run is skipped");
            false
        }
    }
}

async fn finish(p: &Plugins, job: u64) -> PluginSearchPage {
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut all = PluginSearchPage::default();
    loop {
        let page = p.poll(job, all.next).unwrap();
        all.hits.extend(page.hits);
        all.next = page.next;
        all.running = page.running;
        all.errors = page.errors;
        if all.running == 0 {
            return all;
        }
        assert!(Instant::now() < deadline, "the search didn't end");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugins_search_download_and_update() {
    if !python_here() {
        return;
    }
    let base = serve(|path| {
        if path.starts_with("/list?q=big%20buck&c=6") {
            Reply::ok("Big Buck Bunny &amp; friends | 4K;1.5 GB;40\nSintel;700 MiB;7\n")
        } else if path.starts_with("/list") {
            Reply::ok("")
        } else if path == "/versions.txt" {
            Reply::ok("fakeone: 1.10\nfaketwo: 0.9\nother: 3.0\n")
        } else if path == "/fakeone.py" {
            Reply::ok(
                &FAKE_ONE
                    .replace("1.2", "1.10")
                    .replace("Fake One", "Fake One New"),
            )
        } else if path == "/file.torrent" {
            Reply::ok("d4:infoe")
        } else {
            Reply::status(404)
        }
    })
    .await;
    // The plugins' `url` is the test server (fixed up after it started).
    let fix = |s: &str| s.replace("BASE", &base);
    let fake_one = fix(FAKE_ONE);
    let dir = tempfile::tempdir().unwrap();
    let src = tempfile::tempdir().unwrap();
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let p = Plugins::load(dir.path());
    for (id, text) in [
        ("fakeone", fake_one.clone()),
        ("faketwo", fix(FAKE_TWO)),
        ("slowone", SLOW.to_owned()),
        ("broken", BROKEN.to_owned()),
    ] {
        let file = src.path().join(format!("{id}.py"));
        std::fs::write(&file, text).unwrap();
        let got = p
            .install(&http, &format!("\"{}\"", file.display()))
            .await
            .unwrap();
        assert_eq!(got.id, id);
    }
    // A file that isn't a plugin is refused and leaves nothing behind.
    let bad = src.path().join("notplugin.py");
    std::fs::write(&bad, "class notplugin:\n    pass\n").unwrap();
    let e = p
        .install(&http, &bad.display().to_string())
        .await
        .unwrap_err();
    assert!(format!("{e:#}").contains("doesn't load"), "{e:#}");
    assert!(!dir.path().join("search/engines/notplugin.py").exists());

    let list = p.list().await;
    let one = list.iter().find(|x| x.id == "fakeone").unwrap();
    assert_eq!(
        (one.name.as_str(), one.version.as_str(), one.downloads),
        ("Fake One", "1.2", true)
    );
    assert_eq!(one.categories, ["all", "movies"]);
    assert!(!list.iter().find(|x| x.id == "faketwo").unwrap().downloads);

    // "movies": only the plugins that know it; results stream in.
    let job = p.start("big buck", "movies", None).await.unwrap();
    let page = finish(&p, job).await;
    assert!(page.errors.is_empty(), "{:?}", page.errors);
    let names: Vec<&str> = page.hits.iter().map(|h| h.title.as_str()).collect();
    assert_eq!(names, ["Big Buck Bunny & friends | 4K", "Sintel"]);
    let h = &page.hits[0];
    assert_eq!(
        (h.size, h.seeders, h.leechers, h.pub_unix),
        (Some(1_610_612_736), Some(40), Some(1), Some(1_700_000_000))
    );
    assert_eq!(h.indexer, "Fake One");
    assert_eq!(h.plugin.as_deref(), Some("fakeone"));
    assert_eq!(h.info_url, Some(format!("{base}/info/40")));
    assert_eq!(page.hits[1].size, Some(700 * 1024 * 1024));

    // "all": every enabled plugin; the broken one says why, the slow one is stopped.
    p.set_enabled("faketwo", true).unwrap();
    let job = p.start("x", "all", None).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let page = p.poll(job, 0).unwrap();
        if page.running == 1 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "only the slow one should be left"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    p.stop(job);
    let page = p.poll(job, 0).unwrap();
    assert_eq!(page.running, 0);
    assert!(
        page.hits
            .iter()
            .any(|h| h.title == "two x" && h.size.is_none())
    );
    assert_eq!(page.errors.len(), 1, "{:?}", page.errors);
    assert_eq!(page.errors[0].indexer, "Broken");
    assert!(page.errors[0].error.contains("the site changed its pages"));

    // Disabled plugins don't search; a plugin's own download; helpers.download_file.
    p.set_enabled("slowone", false).unwrap();
    p.set_enabled("broken", false).unwrap();
    let page = finish(&p, p.start("x", "all", None).await.unwrap()).await;
    assert!(page.errors.is_empty());
    let own = p.download("fakeone", "https://site/t/1").await.unwrap();
    assert_eq!(
        std::fs::read_to_string(&own).unwrap(),
        "own:https://site/t/1"
    );
    let fetched = p
        .download("faketwo", &format!("{base}/file.torrent"))
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(&fetched).unwrap(), "d4:infoe");
    // Python names the folder in full; the temporary one may have a short name ("RUNNER~1").
    let full = |p: &std::path::Path| std::fs::canonicalize(p).unwrap();
    assert!(full(fetched.as_ref()).starts_with(full(&dir.path().join("search"))));
    assert!(p.download("nothere", "x").await.is_err());
    // helpers.download_file fetches only web addresses: a result naming a local file is refused
    let secret = src.path().join("secret.txt");
    std::fs::write(&secret, "local data").unwrap();
    let file_url = url::Url::from_file_path(&secret).unwrap().to_string();
    assert!(p.download("faketwo", &file_url).await.is_err());

    // Updates from an index: fakeone 1.2 → 1.10 (a newer version, read loosely).
    let done = p.update_from(&http, &format!("{base}/")).await.unwrap();
    assert_eq!(
        done,
        [PluginUpdated {
            id: "fakeone".into(),
            from: "1.2".into(),
            to: "1.10".into(),
            error: None,
        }]
    );
    let list = p.list().await;
    let one = list.iter().find(|x| x.id == "fakeone").unwrap();
    assert_eq!(
        (one.name.as_str(), one.version.as_str()),
        ("Fake One New", "1.10")
    );
    assert!(
        p.update_from(&http, &format!("{base}/"))
            .await
            .unwrap()
            .is_empty()
    );

    p.uninstall("fakeone").await.unwrap();
    assert!(p.list().await.iter().all(|x| x.id != "fakeone"));
}

const FINE: &str = r#"#VERSION: 1.0
class NAME:
    url = 'https://NAME'
    name = 'Fine NAME'
    supported_categories = {'all': ''}
    def search(self, what, cat='all'):
        pass
    def download_torrent(self, info):
        print('magnet:?xt=urn:btih:aa&dn=x ' + info)
"#;

/// One that hangs while it is read, one that ends Python: the others are read all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_that_hangs_or_fails_once_spoils_nothing() {
    if !python_here() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let p = Plugins::load(dir.path());
    let engines = p.engines();
    std::fs::create_dir_all(&engines).unwrap();
    let put = |id: &str, text: &str| {
        std::fs::write(engines.join(format!("{id}.py")), text.replace("NAME", id)).unwrap();
    };
    put("afine", FINE);
    put("bhangs", "import time\ntime.sleep(60)\n");
    put("cquits", "import os\nos._exit(3)\n");
    put("zfine", FINE);
    let mut runner = p.runner().await.unwrap();
    runner.info_limit = Duration::from_secs(4);
    let ids = ["afine", "bhangs", "cquits", "zfine"].map(str::to_owned);
    let said = runner.info_each(&ids).await;
    let of = |id: &str| said.iter().find(|v| v["id"] == id).unwrap();
    assert_eq!((said.len(), &of("zfine")["name"]), (4, &"Fine zfine".into()));
    assert_eq!(of("afine")["name"], "Fine afine");
    assert!(of("bhangs")["error"].as_str().unwrap().contains("didn't finish"));
    assert!(of("cquits")["error"].is_string());
    std::fs::remove_file(engines.join("bhangs.py")).unwrap();
    std::fs::remove_file(engines.join("cquits.py")).unwrap();

    // a module that is not there yet
    put("late", &format!("import sbmissing\n{FINE}"));
    let error = async |again: bool| {
        let view = p.view(again).await;
        view.plugins.iter().find(|x| x.id == "late").unwrap().error.clone()
    };
    assert!(error(false).await.unwrap().contains("sbmissing"));
    std::fs::write(engines.join("sbmissing.py"), "").unwrap();
    assert!(error(false).await.is_some(), "not asked at every look");
    assert_eq!(error(true).await, None, "\"Look again\" reads it again");

    // its own download answers with a magnet
    let got = p.download("afine", "https://site/1").await.unwrap();
    assert_eq!(got, "magnet:?xt=urn:btih:aa&dn=x");

    // of three updates the second does not load: the first and the third are there
    let base = serve(|path| match path {
        "/versions.txt" => Reply::ok("afine: 2.0\nlate: 2.0\nzfine: 2.0\n"),
        "/late.py" => Reply::ok("#VERSION: 2.0\nclass late:\n    nothing\n"),
        _ => {
            let id = path.trim_matches('/').trim_end_matches(".py");
            Reply::ok(&FINE.replace("NAME", id).replace("1.0", "2.0"))
        }
    })
    .await;
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    p.set_enabled("zfine", false).unwrap();
    let done = p.update_from(&http, &format!("{base}/")).await.unwrap();
    let mut failed: Vec<(&str, bool)> = done
        .iter()
        .map(|u| (u.id.as_str(), u.error.is_some()))
        .collect();
    failed.sort();
    assert_eq!(failed, [("afine", false), ("late", true), ("zfine", false)]);
    let list = p.list().await;
    let version = |id: &str| list.iter().find(|x| x.id == id).unwrap().version.clone();
    assert_eq!([version("afine"), version("late"), version("zfine")], ["2.0", "1.0", "2.0"]);
    assert!(!list.iter().find(|x| x.id == "zfine").unwrap().enabled);
}

/// A plugin switched off while the list waits for Python stays off.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_made_while_plugins_are_read_stays() {
    if !python_here() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let p = Plugins::load(dir.path());
    let engines = p.engines();
    std::fs::create_dir_all(&engines).unwrap();
    std::fs::write(engines.join("first.py"), FINE.replace("NAME", "first")).unwrap();
    assert_eq!(p.list().await.len(), 1);
    let slow = format!("import time\ntime.sleep(2)\n{}", FINE.replace("NAME", "slow"));
    std::fs::write(engines.join("slow.py"), slow).unwrap();
    let switch = async {
        tokio::time::sleep(Duration::from_millis(700)).await;
        p.set_enabled("first", false).unwrap();
    };
    let (list, ()) = tokio::join!(p.list(), switch);
    assert_eq!(list.len(), 2);
    assert!(!list.iter().find(|x| x.id == "first").unwrap().enabled);
    assert!(!p.list().await.iter().find(|x| x.id == "first").unwrap().enabled);
}

/// What a plugin starts ends with it, and one that prints without end is stopped.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_leaves_nothing_behind_and_cannot_flood() {
    if !python_here() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let p = Plugins::load(dir.path());
    let engines = p.engines();
    std::fs::create_dir_all(&engines).unwrap();
    // its child writes a file after a while, if it is still there
    let parent = r#"
import os, subprocess, sys, time
from novaprinter import prettyPrinter
class parent:
    url = 'https://p'
    name = 'Parent'
    supported_categories = {'all': ''}
    def search(self, what, cat='all'):
        mark = os.path.join(os.environ['BOLTTORRENT_PLUGIN_TMP'], 'mark')
        code = "import sys,time;time.sleep(4);open(sys.argv[1],'w').write('x')"
        subprocess.Popen([sys.executable, '-c', code, mark],
                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
"#;
    let flood = r#"
from novaprinter import prettyPrinter
class flood:
    url = 'https://f'
    name = 'Flood'
    supported_categories = {'all': ''}
    def search(self, what, cat='all'):
        while True:
            prettyPrinter({'link': 'magnet:?xt=urn:btih:aa', 'name': 'x', 'size': 1, 'seeds': 1,
                           'leech': 1, 'engine_url': self.url, 'desc_link': -1})
"#;
    std::fs::write(engines.join("parent.py"), parent).unwrap();
    std::fs::write(engines.join("flood.py"), flood).unwrap();
    let runner = p.runner().await.unwrap();
    let limit = Duration::from_secs(60);
    runner.search("parent", "all", "x", limit, |_| {}).await.unwrap();
    let started = Instant::now();
    let mut count = 0;
    runner.search("flood", "all", "x", limit, |_| count += 1).await.unwrap();
    assert_eq!(count, 10_000);
    tokio::time::sleep(Duration::from_secs(6).saturating_sub(started.elapsed())).await;
    assert!(!runner.tmp.join("mark").exists(), "the child ended with its parent");
}

/// helpers.py unpacks gzip and deflate a piece at a time and stops past its 64 MiB cap: a
/// small packed answer cannot fill the memory.
#[test]
fn helpers_unpack_with_a_cap() {
    let python::Detected::Ok(found) = python::detect("") else {
        eprintln!("No usable Python on this computer: the unpacking check is skipped");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("helpers.py"), include_str!("py/helpers.py")).unwrap();
    const CHECK: &str = r#"
import sys, gzip, zlib
sys.path.insert(0, sys.argv[1])
import helpers
cap = helpers._MAX_BODY
small = b'hello ' * 1000
assert helpers._unpack(gzip.compress(small), 'gzip') == small
assert helpers._unpack(gzip.compress(small) + gzip.compress(b'x'), '') == small + b'x'
assert helpers._unpack(zlib.compress(small), 'deflate') == small
raw = zlib.compressobj(9, zlib.DEFLATED, -15)
assert helpers._unpack(raw.compress(small) + raw.flush(), 'deflate') == small
assert helpers._unpack(small, '') == small
assert len(helpers._unpack(gzip.compress(b'\0' * cap), 'gzip')) == cap
for packed, body in [('gzip', gzip.compress(b'\0' * (cap + 1))),
                     ('deflate', zlib.compress(b'\0' * (cap + 1))),
                     ('gzip', gzip.compress(b'\0' * (cap // 2)) * 3)]:
    assert len(body) < 1000000
    try:
        helpers._unpack(body, packed)
        raise SystemExit('a bomb was unpacked whole (%s)' % packed)
    except ValueError as e:
        assert 'too big' in str(e), e
for broken in [gzip.compress(small)[:-12], b'\x1f\x8bnot gzip at all']:
    try:
        helpers._unpack(broken, 'gzip')
        raise SystemExit('a broken answer was read')
    except ValueError:
        pass
print('unpacked fine')
"#;
    let mut cmd = std::process::Command::new(&found.exe);
    cmd.args(["-I", "-c", CHECK])
        .arg(dir.path())
        .stdin(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let out = cmd.output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success() && text.contains("unpacked fine"), "{text}");
}
