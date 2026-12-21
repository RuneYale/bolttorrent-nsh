# BoltTorrent's helpers for search plugins written for qBittorrent's search engine.
# Copyright BoltTorrent authors. Licensed under the Apache License, Version 2.0.
#
# Written for BoltTorrent: it gives plugins the functions they import from `helpers`
# (retrieve_url, download_file, htmlentitydecode, headers) without qBittorrent's own files.
# Plugins reach the web over the regular network, like the rest of Intake.

import html
import os
import sys
import tempfile
import urllib.error
import urllib.parse
import urllib.request
import zlib

_USER_AGENT = 'Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:128.0) Gecko/20100101 Firefox/128.0'

# Plugins read and extend this for their own requests.
headers = {'User-Agent': _USER_AGENT}


def getBrowserUserAgent():
    return _USER_AGENT


def enable_socks_proxy(enable=True):
    """Kept for plugins that call it: BoltTorrent's plugins always use the regular network."""
    return None


def htmlentitydecode(s):
    return html.unescape(s)


_WEB_SCHEMES = ('http', 'https')
# The most a page or a .torrent may weigh.
_MAX_BODY = 64 * 1024 * 1024


def _check_web(url):
    """Only web addresses: never file://, ftp:// or anything else a search result could name."""
    scheme = urllib.parse.urlsplit(str(url)).scheme.lower()
    if scheme not in _WEB_SCHEMES:
        raise ValueError('only http and https addresses can be fetched, not %r' % (scheme or url))


class _WebOnlyRedirects(urllib.request.HTTPRedirectHandler):
    """Follows a redirect only to another http or https address."""

    def redirect_request(self, req, fp, code, msg, hdrs, newurl):
        _check_web(newurl)
        return super().redirect_request(req, fp, code, msg, hdrs, newurl)


def _opener(ssl_context):
    # Built from scratch, so no file:// or ftp:// handler is in it at all.
    handlers = [
        urllib.request.ProxyHandler(),
        urllib.request.UnknownHandler(),
        urllib.request.HTTPHandler(),
        urllib.request.HTTPSHandler(context=ssl_context),
        urllib.request.HTTPDefaultErrorHandler(),
        _WebOnlyRedirects(),
        urllib.request.HTTPErrorProcessor(),
    ]
    opener = urllib.request.OpenerDirector()
    for h in handlers:
        opener.add_handler(h)
    return opener


def _fetch(url, custom_headers=None, request_data=None, ssl_context=None):
    """The answer and its body, unpacked when the server packed it."""
    _check_web(url)
    hdrs = dict(headers)
    hdrs.update(custom_headers or {})
    data = request_data
    if isinstance(data, str):
        data = data.encode('utf-8')
    elif isinstance(data, dict):
        data = urllib.parse.urlencode(data).encode('utf-8')
    req = urllib.request.Request(url, data=data, headers=hdrs)
    resp = _opener(ssl_context).open(req, timeout=30)
    body = resp.read(_MAX_BODY + 1)
    if len(body) > _MAX_BODY:
        raise ValueError('the answer is too big')
    packed = (resp.headers.get('Content-Encoding') or '').lower()
    return resp, _unpack(body, packed)


def _inflate(body, wbits, members):
    """Unpacks `body` a piece at a time and gives up as soon as it passes _MAX_BODY, so a
    small packed answer cannot fill the memory. `members`: gzip files may follow each other."""
    out = b''
    data = body
    while data:
        d = zlib.decompressobj(wbits)
        out += d.decompress(data, _MAX_BODY + 1 - len(out))
        if len(out) > _MAX_BODY or d.unconsumed_tail:
            raise ValueError('the unpacked answer is too big')
        out += d.flush()
        if len(out) > _MAX_BODY:
            raise ValueError('the unpacked answer is too big')
        if not d.eof:
            raise ValueError('the packed answer is cut short')
        data = d.unused_data if members else b''
        if members and data and not data.startswith(b'\x1f\x8b'):
            break
    return out


def _unpack(body, packed):
    """The body as the server meant it: gzip and deflate unpacked, at most _MAX_BODY bytes."""
    try:
        if packed == 'gzip' or body[:2] == b'\x1f\x8b':
            return _inflate(body, 16 + zlib.MAX_WBITS, True)
        if packed == 'deflate':
            try:
                return _inflate(body, zlib.MAX_WBITS, False)
            except zlib.error:
                return _inflate(body, -zlib.MAX_WBITS, False)
    except zlib.error as e:
        raise ValueError('the packed answer is broken: %s' % e)
    return body


def _site(url):
    return urllib.parse.urlsplit(url).netloc or url


def retrieve_url(url, custom_headers={}, request_data=None, ssl_context=None,
                 unescape_html_entities=True):
    """The page at `url` as text; empty when it can't be read (the reason goes to stderr)."""
    try:
        resp, body = _fetch(url, custom_headers, request_data, ssl_context)
    except urllib.error.HTTPError as e:
        print('%s answered HTTP %d' % (_site(url), e.code), file=sys.stderr)
        return ''
    except (urllib.error.URLError, OSError, ValueError) as e:
        reason = getattr(e, 'reason', e)
        print('Could not reach %s: %s' % (_site(url), reason), file=sys.stderr)
        return ''
    charset = resp.headers.get_content_charset() or 'utf-8'
    try:
        text = body.decode(charset, 'replace')
    except LookupError:
        text = body.decode('utf-8', 'replace')
    if unescape_html_entities:
        text = html.unescape(text)
    return text


def download_file(url, referer=None, ssl_context=None):
    """Saves the .torrent at `url` to a temporary file; returns "<path> <url>"."""
    extra = {'Referer': referer} if referer else {}
    _, body = _fetch(url, extra, None, ssl_context)
    folder = os.environ.get('BOLTTORRENT_PLUGIN_TMP') or None
    if folder:
        os.makedirs(folder, exist_ok=True)
    fd, path = tempfile.mkstemp(suffix='.torrent', dir=folder)
    with os.fdopen(fd, 'wb') as f:
        f.write(body)
    # the Microsoft Store's Python may keep what it writes in a folder of its own
    return os.path.realpath(path) + ' ' + url
