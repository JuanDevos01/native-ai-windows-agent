---
name: news-briefing
description: "Morning news briefing from RSS feeds (BBC, Al Jazeera, Reuters via Google News) without a browser. Read this BEFORE setting up or changing a news / headlines / briefing job, or when news sites block the browser."
metadata: {"nanobot":{"always":false}}
---

# News briefing - fetch with a script, write in one call

Opening news sites with the browser is slow and expensive: pages are large,
reuters.com blocks automated readers (DataDome), and every page stays in the
conversation and is resent with each later step. One browser-based briefing
used 11 model calls and 363k tokens.

`fetch_news.py` (next to this file) reads the sites' RSS feeds instead and
prints compact text, ~1-2k tokens for three sources. Standard library only.

```
python fetch_news.py                 # BBC News, Al Jazeera, Reuters (via Google News)
python fetch_news.py --max 6 --links
python fetch_news.py --feed "BBC=https://feeds.bbci.co.uk/news/rss.xml" --feed "NOS=https://feeds.nos.nl/nosnieuwsalgemeen"
```

A feed that fails is printed as `FAILED: <reason>`; the exit code is 1 only
if every feed failed.

## As a scheduled job (recommended)

Let Metis run the script itself and give the output to the model in ONE call
with no tools - it can only write the briefing, not go browsing:

```
metis cron add --name news-daily --cron "0 0 11 * * *" \
  --command "python \"<path to this folder>\fetch_news.py\"" \
  --message "Write a concise morning briefing: the top 3-5 stories across these sources. Say which source each came from. If a source FAILED, say so in one line." \
  --deliver --channel telegram --to <chat_id>
```

## Useful feeds

| Source | RSS |
|---|---|
| BBC News | https://feeds.bbci.co.uk/news/rss.xml |
| BBC World | https://feeds.bbci.co.uk/news/world/rss.xml |
| Al Jazeera | https://www.aljazeera.com/xml/rss/all.xml |
| Reuters (via Google News) | https://news.google.com/rss/search?q=when:1d+site:reuters.com&hl=en-US&gl=US&ceid=US:en |
| Any site via Google News | https://news.google.com/rss/search?q=when:1d+site:<domain>&hl=en-US&gl=US&ceid=US:en |
