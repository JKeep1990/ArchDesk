# ArchDesk landing page

Static, self-contained page: plain HTML + CSS + vanilla JS, no build step, no CDNs, no web fonts,
no trackers, no cookies. All URLs are relative, so it works from any sub-path.

```
site/
  index.html              page (RU text as the no-JS fallback)
  assets/css/style.css    design tokens in :root + styles
  assets/js/i18n.js       the one RU/EN dictionary
  assets/js/app.js        release config, language switch, mobile menu, video
  assets/img/favicon.svg
  assets/img/ru/*.webp    RU screenshots (dark theme, 150 %)
  assets/img/en/*.webp    EN screenshots
  video/                  promo videos + captions go here
  tools/check_i18n.py     i18n coverage check (stdlib only)
```

## Preview

```
cd site
python -m http.server 8000
```

Open <http://localhost:8000/>. Note: Python's built-in server does not support HTTP Range requests,
so seeking inside the video does not work there; any normal web server is fine.

## Download link and version

One constant at the top of `assets/js/app.js`:

```js
const ARCHDESK_RELEASE = {
  version: "0.1.0",
  downloadUrl: "https://github.com/JKeep1990/ArchDesk/releases/latest/download/ArchDesk.zip",
  exeUrl: "https://github.com/JKeep1990/ArchDesk/releases/latest/download/ArchDesk.exe",
  apkUrl: "https://github.com/JKeep1990/ArchDesk/releases/latest/download/ArchDesk.apk",
  releasesUrl: "https://github.com/JKeep1990/ArchDesk/releases",
  repoUrl: "https://github.com/JKeep1990/ArchDesk",
};
```

JS writes these into every `a[data-download]`, `a[data-releases]`, `a[data-repo]` and `[data-version]`.
The same hrefs and the `v0.1.0` text are also in `index.html` as the no-JS fallback; keep them in sync
when they change.

The download link only works once the repository and its release are public: until then GitHub
answers 404 to anonymous visitors.

## Adding the videos

Put these files into `site/video/`:

| File | Purpose |
|---|---|
| `archdesk-ru.mp4`, `archdesk-en.mp4` | H.264/AAC MP4, one per language |
| `archdesk-ru.vtt`, `archdesk-en.vtt` | WebVTT captions |

Posters are the session screenshots (`assets/img/<lang>/session.webp`); change `data-poster-ru` /
`data-poster-en` on `<video id="promo-video">` to use dedicated poster images.

Until a language's MP4 exists, the page shows a "Video coming soon" placeholder. The check is a
`HEAD` request for the file (when it fails, the browser logs one 404 line in the console; this goes
away once the files are uploaded) plus a fallback on the video `error` event. Opened from `file://`,
the placeholder is always shown. On a language switch the player swaps source, poster and captions
and resumes at the same position, assuming both language versions share one edit.

## Translations

Every visible string goes through `assets/js/i18n.js` (`{ "ru": {...}, "en": {...} }`):

- text: `data-i18n="key"` on a leaf element (its whole text is replaced);
- attributes: `data-i18n-attr="alt:key;aria-label:key2"`;
- language-independent text (brand, key names, version, "Windows 10/11"): `data-i18n-skip`;
- language-specific images: `data-src-ru` / `data-src-en`.

The language is the saved choice (localStorage `archdesk.lang`), otherwise `navigator.language`
(`ru*` gives RU, anything else EN).

Run the check after any change to the page or dictionary:

```
python site/tools/check_i18n.py
```

It fails with a list when a key is missing or unused, a value is empty, visible text or a
translatable attribute is not covered, an RU value has no Cyrillic or an EN value has Cyrillic,
the RU fallback in the HTML differs from the dictionary, an image is missing, or the tag
structure is unbalanced.
