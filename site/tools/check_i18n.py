#!/usr/bin/env python3
"""Check the landing page's i18n coverage (stdlib only).

Usage:  python tools/check_i18n.py        (from site/, or any directory)

Fails (exit 1) with a list of problems when:
  * a key used in index.html or app.js is missing in either language;
  * a dictionary key is unused, or exists in one language only;
  * a value is empty;
  * an element with visible text has neither data-i18n nor data-i18n-skip (on itself or an ancestor);
  * a translatable attribute (alt, aria-label, title, placeholder, label, meta content) is not
    listed in data-i18n-attr;
  * an RU value has no Cyrillic, or an EN value has Cyrillic;
  * a data-i18n element has child elements (its text is replaced wholesale on switch);
  * the RU fallback text in the HTML differs from the RU dictionary value;
  * an image named in data-src-ru / data-src-en does not exist;
  * the HTML tag structure is unbalanced.
"""
from __future__ import annotations

import json
import re
import sys
from html.parser import HTMLParser
from pathlib import Path

SITE = Path(__file__).resolve().parent.parent
HTML_FILE = SITE / "index.html"
DICT_FILE = SITE / "assets" / "js" / "i18n.js"
APP_FILE = SITE / "assets" / "js" / "app.js"
LANGS = ("ru", "en")

VOID = {"area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "source", "track", "wbr"}
NO_TEXT = {"script", "style"}
# Inside inline SVG, text is not expected; <title>/<desc> in SVG would still be caught.
TRANSLATABLE_ATTRS = ("alt", "aria-label", "title", "placeholder", "label")
META_CONTENT_NAMES = {"description", "og:title", "og:description", "twitter:title", "twitter:description"}
CYRILLIC = re.compile(r"[Ѐ-ӿ]")
HAS_WORD = re.compile(r"[^\W_]", re.UNICODE)  # any letter or digit
KEY_LITERAL = re.compile(r"""["']([a-z][\w-]*(?:\.[\w-]+)+)["']""")
T_CALL = re.compile(r"""\bt\(\s*["']([^"']+)["']\s*\)""")


def load_dict() -> dict:
    text = DICT_FILE.read_text(encoding="utf-8")
    text = re.sub(r"/\*.*?\*/", "", text, flags=re.S)
    start, end = text.find("{"), text.rfind("}")
    if start < 0 or end < 0:
        raise SystemExit(f"check_i18n: cannot find the dictionary object in {DICT_FILE}")
    try:
        return json.loads(text[start : end + 1])
    except json.JSONDecodeError as e:
        raise SystemExit(f"check_i18n: {DICT_FILE.name} is not plain JSON inside the assignment: {e}")


def norm(s: str) -> str:
    return " ".join(s.split())


class Node:
    __slots__ = ("tag", "attrs", "line", "skip", "key", "text", "has_child")

    def __init__(self, tag, attrs, line, inherited_skip):
        self.tag = tag
        self.attrs = attrs
        self.line = line
        self.skip = inherited_skip or "data-i18n-skip" in attrs
        self.key = attrs.get("data-i18n")
        self.text = []
        self.has_child = False


class Scanner(HTMLParser):
    def __init__(self):
        super().__init__(convert_charrefs=True)
        self.stack: list[Node] = []
        self.problems: list[str] = []
        self.used: dict[str, list[str]] = {}  # key -> places
        self.fallback: list[tuple[str, str, int]] = []  # (key, html text, line)
        self.images: list[tuple[str, int]] = []

    # -- helpers --
    def use(self, key: str, where: str):
        self.used.setdefault(key, []).append(where)

    def where(self, tag: str, line: int) -> str:
        return f"index.html:{line} <{tag}>"

    def handle_starttag(self, tag, attrs_list):
        self._open(tag, attrs_list, void=tag in VOID)

    def handle_startendtag(self, tag, attrs_list):
        self._open(tag, attrs_list, void=True)

    def _open(self, tag, attrs_list, void):
        attrs = {k: (v if v is not None else "") for k, v in attrs_list}
        line = self.getpos()[0]
        parent = self.stack[-1] if self.stack else None
        if parent is not None:
            parent.has_child = True
            if parent.key:
                self.problems.append(
                    f"{self.where(parent.tag, parent.line)} data-i18n=\"{parent.key}\" contains a child <{tag}>"
                    " (its content is replaced on switch; move the key to a leaf element)"
                )
        node = Node(tag, attrs, line, parent.skip if parent else False)
        here = self.where(tag, line)

        if node.key is not None:
            if not node.key.strip():
                self.problems.append(f"{here} has an empty data-i18n")
            else:
                self.use(node.key, here)

        covered = set()
        spec = attrs.get("data-i18n-attr")
        if spec is not None:
            for pair in filter(None, (p.strip() for p in spec.split(";"))):
                if ":" not in pair:
                    self.problems.append(f"{here} malformed data-i18n-attr part \"{pair}\" (want attr:key)")
                    continue
                attr, key = (x.strip() for x in pair.split(":", 1))
                if not attr or not key:
                    self.problems.append(f"{here} malformed data-i18n-attr part \"{pair}\"")
                    continue
                covered.add(attr)
                self.use(key, here)
                if attr in attrs and attrs[attr].strip():
                    self.fallback.append((key, attrs[attr], line))

        if not node.skip:
            for attr in TRANSLATABLE_ATTRS:
                if attrs.get(attr, "").strip() and attr not in covered:
                    self.problems.append(f"{here} attribute {attr}=\"{attrs[attr]}\" is not in data-i18n-attr")
            if tag == "meta":
                name = attrs.get("name") or attrs.get("property") or ""
                if name in META_CONTENT_NAMES and "content" not in covered:
                    self.problems.append(f"{here} meta {name} content is not in data-i18n-attr")

        for lang in LANGS:
            src = attrs.get(f"data-src-{lang}")
            if src is not None:
                self.images.append((src, line))
        if tag == "img" and ("data-src-ru" in attrs) != ("data-src-en" in attrs):
            self.problems.append(f"{here} has only one of data-src-ru / data-src-en")

        if not void:
            self.stack.append(node)
        else:
            self._close_node(node)

    def handle_endtag(self, tag):
        if tag in VOID:
            return
        if not self.stack:
            self.problems.append(f"index.html:{self.getpos()[0]} stray </{tag}>")
            return
        if self.stack[-1].tag != tag:
            open_tags = [n.tag for n in self.stack]
            if tag not in open_tags:
                self.problems.append(f"index.html:{self.getpos()[0]} stray </{tag}>")
                return
            while self.stack[-1].tag != tag:
                n = self.stack.pop()
                self.problems.append(
                    f"{self.where(n.tag, n.line)} is not closed before </{tag}> at line {self.getpos()[0]}"
                )
                self._close_node(n)
        self._close_node(self.stack.pop())

    def handle_data(self, data):
        if not self.stack:
            if HAS_WORD.search(data):
                self.problems.append(f"index.html:{self.getpos()[0]} text outside any element: {data.strip()[:40]!r}")
            return
        node = self.stack[-1]
        if node.tag in NO_TEXT:
            return
        node.text.append(data)

    def _close_node(self, node: Node):
        text = norm("".join(node.text))
        if node.tag in NO_TEXT:
            return
        if HAS_WORD.search(text) and not node.skip and node.key is None:
            self.problems.append(
                f"{self.where(node.tag, node.line)} visible text without data-i18n or data-i18n-skip: {text[:60]!r}"
            )
        if node.key and text:
            self.fallback.append((node.key, text, node.line))

    def close(self):
        super().close()
        for n in self.stack:
            self.problems.append(f"{self.where(n.tag, n.line)} is never closed")


def main() -> int:
    if hasattr(sys.stdout, "reconfigure"):
        sys.stdout.reconfigure(errors="backslashreplace")  # Cyrillic on legacy consoles
    problems: list[str] = []
    data = load_dict()

    for lang in LANGS:
        if not isinstance(data.get(lang), dict):
            raise SystemExit(f"check_i18n: dictionary has no '{lang}' table")
    ru, en = data["ru"], data["en"]

    scanner = Scanner()
    scanner.feed(HTML_FILE.read_text(encoding="utf-8"))
    scanner.close()
    problems += scanner.problems
    used = dict(scanner.used)

    # Keys referenced from app.js: explicit t("...") calls must exist; any key-like literal counts as used.
    app = APP_FILE.read_text(encoding="utf-8")
    all_keys = set(ru) | set(en)
    for key in T_CALL.findall(app):
        used.setdefault(key, []).append("app.js t()")
    for key in KEY_LITERAL.findall(app):
        if key in all_keys:
            used.setdefault(key, []).append("app.js")

    for key, places in sorted(used.items()):
        for lang, table in (("ru", ru), ("en", en)):
            if key not in table:
                problems.append(f"missing key [{lang}] \"{key}\" (used at {places[0]})")

    for key in sorted(all_keys - set(used)):
        problems.append(f"unused dictionary key \"{key}\"")
    for key in sorted(set(ru) ^ set(en)):
        only = "ru" if key in ru else "en"
        problems.append(f"key \"{key}\" exists only in [{only}]")

    for lang, table in (("ru", ru), ("en", en)):
        for key, value in table.items():
            if not isinstance(value, str) or not value.strip():
                problems.append(f"empty value [{lang}] \"{key}\"")
                continue
            if lang == "ru" and not CYRILLIC.search(value):
                problems.append(f"RU value without Cyrillic \"{key}\": {value!r}")
            if lang == "en" and CYRILLIC.search(value):
                problems.append(f"EN value with Cyrillic \"{key}\": {value!r}")

    for key, text, line in scanner.fallback:
        if key in ru and norm(ru[key]) != norm(text):
            problems.append(f"index.html:{line} RU fallback for \"{key}\" differs from the dictionary: {text[:60]!r}")

    for src, line in scanner.images:
        if not (SITE / src).is_file():
            problems.append(f"index.html:{line} image not found: {src}")

    if problems:
        print(f"check_i18n: {len(problems)} problem(s)")
        for p in problems:
            print("  - " + p)
        return 1
    print(
        f"check_i18n: OK - {len(ru)} keys in each of {', '.join(LANGS)}; "
        f"{sum(len(v) for v in scanner.used.values())} uses in index.html, "
        f"{len(scanner.images)} language-specific image sources, all present"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
