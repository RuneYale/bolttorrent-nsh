# BoltTorrent's runner for search plugins written for qBittorrent's search engine.
# Copyright BoltTorrent authors. Licensed under the Apache License, Version 2.0.
#
#   sbnova.py info <engines> <id>...             one JSON line per plugin
#   sbnova.py search <engines> <id> <category> <words>...
#   sbnova.py download <engines> <id> <url>      prints "<path> <url>"
#
# A plugin is <engines>/<id>.py with a class of the same name. Search results go to stdout
# (novaprinter.prettyPrinter); everything else to stderr.

import importlib
import json
import os
import sys
import urllib.parse

HERE = os.path.dirname(os.path.abspath(__file__))


def load(engines, pid):
    for i, folder in enumerate((HERE, engines)):
        if folder not in sys.path:
            sys.path.insert(i, folder)
    module = importlib.import_module(pid)
    return getattr(module, pid)


def info(engines, ids):
    for pid in ids:
        try:
            cls = load(engines, pid)
            cats = getattr(cls, 'supported_categories', {'all': ''})
            out = {
                'id': pid,
                'name': str(cls.name),
                'url': str(cls.url),
                'categories': sorted(str(c) for c in cats),
                'downloads': callable(getattr(cls, 'download_torrent', None)),
            }
        except BaseException as e:  # a broken plugin is reported, the others still load
            out = {'id': pid, 'error': '%s: %s' % (type(e).__name__, e)}
        print(json.dumps(out), flush=True)


def search(engines, pid, category, words):
    engine = load(engines, pid)()
    engine.search(urllib.parse.quote(' '.join(words)), category)


def download(engines, pid, url):
    engine = load(engines, pid)()
    if callable(getattr(engine, 'download_torrent', None)):
        engine.download_torrent(url)
    else:
        import helpers
        print(helpers.download_file(url), flush=True)


def main(argv):
    for stream in (sys.stdout, sys.stderr):
        stream.reconfigure(encoding='utf-8', errors='replace')
    if len(argv) >= 3 and argv[0] == 'info':
        info(argv[1], argv[2:])
    elif len(argv) >= 4 and argv[0] == 'search':
        search(argv[1], argv[2], argv[3], argv[4:])
    elif len(argv) == 4 and argv[0] == 'download':
        download(argv[1], argv[2], argv[3])
    else:
        print('usage: sbnova.py info|search|download ...', file=sys.stderr)
        return 2
    return 0


if __name__ == '__main__':
    sys.exit(main(sys.argv[1:]))
