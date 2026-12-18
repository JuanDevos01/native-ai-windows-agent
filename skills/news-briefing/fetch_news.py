"""Fetch news headlines from RSS feeds as compact plain text.

Used by the scheduled news briefing: Metis runs this itself (no model, no
browser), then hands the output to the model in ONE call to write the
briefing. Standard library only.

    python fetch_news.py                      # the default feeds below
    python fetch_news.py --max 6 --links
    python fetch_news.py --feed "BBC=https://feeds.bbci.co.uk/news/rss.xml" --feed "..."

Exit code 0 if at least one feed worked, 1 if all failed. A feed that fails
is listed as FAILED with the reason, so the briefing can say so.
"""

import argparse
import html
import re
import sys
import urllib.request
import xml.etree.ElementTree as ET
from email.utils import parsedate_to_datetime

DEFAULT_FEEDS = [
    ("BBC News", "https://feeds.bbci.co.uk/news/rss.xml"),
    ("Al Jazeera", "https://www.aljazeera.com/xml/rss/all.xml"),
    # reuters.com blocks automated readers (DataDome); Google News carries its headlines.
    ("Reuters (via Google News)",
     "https://news.google.com/rss/search?q=when:1d+site:reuters.com&hl=en-US&gl=US&ceid=US:en"),
]

UA = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0 Safari/537.36"
TAG = re.compile(r"<[^>]+>")
SPACE = re.compile(r"\s+")


def clean(text, limit):
    text = SPACE.sub(" ", html.unescape(TAG.sub(" ", text or ""))).strip()
    return text if len(text) <= limit else text[: limit - 1].rstrip() + "…"


def when(pub):
    try:
        return parsedate_to_datetime(pub).strftime("%d %b %H:%M UTC")
    except Exception:
        return ""


def fetch(url, timeout):
    req = urllib.request.Request(url, headers={"User-Agent": UA, "Accept": "application/rss+xml, application/xml, text/xml"})
    with urllib.request.urlopen(req, timeout=timeout) as r:
        return r.read()


def items(xml_bytes):
    root = ET.fromstring(xml_bytes)
    for it in root.iter("item"):
        yield {
            "title": it.findtext("title") or "",
            "desc": it.findtext("description") or "",
            "link": it.findtext("link") or "",
            "pub": it.findtext("pubDate") or "",
        }


def main():
    if hasattr(sys.stdout, "reconfigure"):
        sys.stdout.reconfigure(encoding="utf-8")
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--feed", action="append", help='"Name=URL" (repeatable; replaces the defaults)')
    ap.add_argument("--max", type=int, default=8, help="headlines per feed (default 8)")
    ap.add_argument("--links", action="store_true", help="include article links")
    ap.add_argument("--timeout", type=int, default=25)
    a = ap.parse_args()

    feeds = DEFAULT_FEEDS
    if a.feed:
        feeds = [tuple(f.split("=", 1)) for f in a.feed if "=" in f]

    worked = 0
    for name, url in feeds:
        print(f"## {name}")
        try:
            got = list(items(fetch(url, a.timeout)))[: a.max]
        except Exception as e:  # network, HTTP status, bad XML
            print(f"FAILED: {type(e).__name__}: {e}\n")
            continue
        if not got:
            print("FAILED: the feed had no items\n")
            continue
        worked += 1
        for i, it in enumerate(got, 1):
            # Google News appends " - Source" to every title; the section says it.
            title = clean(re.sub(r"\s+-\s+Reuters$", "", it["title"]), 200)
            stamp = when(it["pub"])
            print(f"{i}. {title}" + (f"  ({stamp})" if stamp else ""))
            desc = clean(it["desc"], 240)
            repeats_title = desc.lower().startswith(title.lower()[:40])
            if desc and not repeats_title and "google news" not in desc.lower():
                print(f"   {desc}")
            if a.links and it["link"]:
                print(f"   {it['link']}")
        print()

    sys.exit(0 if worked else 1)


if __name__ == "__main__":
    main()
