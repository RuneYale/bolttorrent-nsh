# BoltTorrent's result printer for search plugins written for qBittorrent's search engine.
# Copyright BoltTorrent authors. Licensed under the Apache License, Version 2.0.
#
# One result per line on stdout:
#   link|name|size|seeds|leech|engine_url|desc_link|pub_date
# The name may hold "|", so it is percent-encoded ("%" and "|" only); the other fields have
# "|" written as %7C. Unknown numbers are -1.

import re
import sys
import threading

_lock = threading.Lock()
_UNITS = {'': 0, 'K': 1, 'M': 2, 'G': 3, 'T': 4, 'P': 5}


def anySizeToBytes(size_string):
    """'1.5 GB', '700 MiB', '1,024 KB' or a number -> bytes; -1 when it can't be read."""
    if isinstance(size_string, bool):
        return -1
    if isinstance(size_string, (int, float)):
        return int(size_string)
    m = re.match(r'^\s*([\d.,]+)\s*([KMGTP]?)(?:i?B|i?b)?\s*$', str(size_string), re.IGNORECASE)
    if not m:
        return -1
    number = m.group(1).replace(',', '')
    try:
        value = float(number)
    except ValueError:
        return -1
    return int(round(value * 1024 ** _UNITS[m.group(2).upper()]))


def _field(value):
    return str(value).replace('|', '%7C').replace('\r', ' ').replace('\n', ' ')


def prettyPrinter(d):
    name = str(d.get('name', '')).replace('%', '%25').replace('|', '%7C')
    name = name.replace('\r', ' ').replace('\n', ' ')
    line = '|'.join([
        _field(d.get('link', '')),
        name,
        str(anySizeToBytes(d.get('size', -1))),
        _field(d.get('seeds', -1)),
        _field(d.get('leech', -1)),
        _field(d.get('engine_url', '')),
        _field(d.get('desc_link', -1)),
        _field(d.get('pub_date', -1)),
    ])
    with _lock:
        sys.stdout.write(line + '\n')
        sys.stdout.flush()
