#!/usr/bin/env python3
"""Build-time a11y gate over prerendered docs/build HTML.

Asserts:
- <main> / <nav aria-label> landmarks on every real doc page
- single <h1> + non-skipping heading order
- accessible names on the search, theme, and sidebar buttons
- light+dark WCAG AA contrast from wyrd-tokens.css (text+muted on bg)

Checks exactly the published content pages (every non-draft page in
src/content/docs), so a landing-only build is valid. The home page and 404.html
render without the doc shell and are exempt. Requires: `mise run docs:build`.
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

from generate_llms_txt import CONTENT_DIR, read_frontmatter, slug_for


DOCS_ROOT = Path(__file__).resolve().parents[1]
BUILD_DIR = DOCS_ROOT / "build"
TOKENS_CSS = DOCS_ROOT / "src" / "styles" / "wyrd-tokens.css"
WCAG_AA = 4.5

# ─── WCAG contrast helpers ────────────────────────────────────────────────────

def _linearise(c: int) -> float:
    s = c / 255.0
    return s / 12.92 if s <= 0.04045 else ((s + 0.055) / 1.055) ** 2.4


def _luminance(hex_color: str) -> float:
    h = hex_color.lstrip("#")
    if len(h) == 3:
        h = "".join(ch * 2 for ch in h)
    r, g, b = int(h[0:2], 16), int(h[2:4], 16), int(h[4:6], 16)
    return 0.2126 * _linearise(r) + 0.7152 * _linearise(g) + 0.0722 * _linearise(b)


def contrast_ratio(c1: str, c2: str) -> float:
    l1, l2 = _luminance(c1), _luminance(c2)
    hi, lo = max(l1, l2), min(l1, l2)
    return (hi + 0.05) / (lo + 0.05)


# ─── Token parsing ────────────────────────────────────────────────────────────

_HEX = re.compile(r'--([\w-]+)\s*:\s*(#[0-9a-fA-F]{3,6})')


def _parse_theme_block(css: str, theme: str) -> dict[str, str]:
    """Return CSS custom-property → hex value map for a [data-theme="<theme>"] block."""
    pat = re.compile(
        r':root\[data-theme=["\']' + re.escape(theme) + r'["\'][^{]*\{([^}]+)\}',
        re.DOTALL,
    )
    m = pat.search(css)
    if not m:
        return {}
    return {f"--{name}": val for name, val in _HEX.findall(m.group(1))}


def check_contrast(css: str) -> list[str]:
    failures: list[str] = []
    pairs = [
        ("--text", "--bg", "body text"),
        ("--muted", "--bg", "muted text"),
    ]
    for theme in ("light", "dark"):
        tokens = _parse_theme_block(css, theme)
        for fg_name, bg_name, label in pairs:
            fg = tokens.get(fg_name)
            bg = tokens.get(bg_name)
            if fg is None or bg is None:
                failures.append(f"[{theme}] missing token {fg_name!r} or {bg_name!r} in wyrd-tokens.css")
                continue
            ratio = contrast_ratio(fg, bg)
            if ratio < WCAG_AA:
                failures.append(
                    f"[{theme}] {label}: {fg_name}={fg} on {bg_name}={bg} "
                    f"contrast {ratio:.2f} < {WCAG_AA} (WCAG AA)"
                )
    return failures


# ─── HTML structural checks ───────────────────────────────────────────────────

_HEADING = re.compile(r'<h([1-6])\b', re.IGNORECASE)
_BUTTON_TAG = re.compile(r'<button\b([^>]*)>', re.IGNORECASE)
_ARIA_LABEL = re.compile(r'\baria-label\s*=\s*["\']([^"\']*)["\']', re.IGNORECASE)
_ARIA_EXPANDED = re.compile(r'\baria-expanded\s*=', re.IGNORECASE)
_ARIA_CONTROLS = re.compile(r'\baria-controls\s*=', re.IGNORECASE)


def _has_main(html: str) -> bool:
    return bool(re.search(r'<main\b', html, re.IGNORECASE))


def _has_nav_with_label(html: str) -> bool:
    for m in re.finditer(r'<nav\b([^>]*)', html, re.IGNORECASE):
        if _ARIA_LABEL.search(m.group(1)):
            return True
    return False


def _heading_levels(html: str) -> list[int]:
    return [int(m.group(1)) for m in _HEADING.finditer(html)]


def _heading_order_ok(levels: list[int]) -> bool:
    for a, b in zip(levels, levels[1:]):
        if b > a + 1:
            return False
    return True


def _buttons(html: str) -> list[tuple[str, str]]:
    """Return list of (full_attrs, aria_label_or_empty) for every <button>."""
    result = []
    for m in _BUTTON_TAG.finditer(html):
        attrs = m.group(1)
        label_m = _ARIA_LABEL.search(attrs)
        result.append((attrs, label_m.group(1) if label_m else ""))
    return result


def _has_search_button_with_label(html: str) -> bool:
    for attrs, label in _buttons(html):
        if "search" in label.lower():
            return True
    return False


def _has_theme_toggle_with_label(html: str) -> bool:
    """A button whose accessible name says it changes the theme."""
    return any("theme" in label.lower() for _attrs, label in _buttons(html))


def _has_nav_drawer_control(html: str) -> bool:
    """A button that opens the sidebar on narrow screens: named for the
    sidebar and exposing the drawer state it controls."""
    return any(
        ("sidebar" in label.lower() or "navigation" in label.lower())
        and _ARIA_EXPANDED.search(attrs)
        and _ARIA_CONTROLS.search(attrs)
        for attrs, label in _buttons(html)
    )


def check_page(path: Path) -> list[str]:
    failures: list[str] = []
    html = path.read_text(encoding="utf-8")
    name = str(path.relative_to(BUILD_DIR))

    if not _has_main(html):
        failures.append(f"{name}: missing <main> landmark")
    if not _has_nav_with_label(html):
        failures.append(f"{name}: missing <nav> with aria-label")

    levels = _heading_levels(html)
    h1_count = levels.count(1)
    if h1_count != 1:
        failures.append(f"{name}: expected 1 <h1>, found {h1_count}")
    if not _heading_order_ok(levels):
        failures.append(f"{name}: heading levels skip a step: {levels}")

    if not _has_search_button_with_label(html):
        failures.append(f"{name}: search button missing aria-label")
    if not _has_theme_toggle_with_label(html):
        failures.append(f"{name}: theme button missing aria-label")
    if not _has_nav_drawer_control(html):
        failures.append(f"{name}: sidebar button missing an accessible name, aria-expanded, or aria-controls")

    return failures


# ─── Main ─────────────────────────────────────────────────────────────────────

def published_pages() -> list[Path]:
    """Expected HTML for every published page, mirroring content.ts allSlugs()."""
    return sorted(
        BUILD_DIR / slug_for(path) / "index.html"
        for path in CONTENT_DIR.rglob("*")
        if path.suffix in {".md", ".mdx"} and read_frontmatter(path).get("draft") != "true"
    )


def main() -> int:
    if not BUILD_DIR.exists():
        print(f"Build dir not found: {BUILD_DIR}\nRun 'mise run docs:build' first.")
        return 1

    failures: list[str] = []

    # The home route must be emitted even when no content page is published.
    if not (BUILD_DIR / "index.html").exists():
        failures.append(
            "build/index.html missing — prerender truncated (home route did not emit)"
        )

    if not TOKENS_CSS.exists():
        failures.append(f"wyrd-tokens.css not found at {TOKENS_CSS}")
    else:
        failures.extend(check_contrast(TOKENS_CSS.read_text(encoding="utf-8")))

    # Fail closed on a truncated prerender: a page that throws at render is
    # silently dropped while the build still exits 0.
    pages = published_pages()
    missing = [page for page in pages if not page.exists()]
    failures.extend(
        f"{page.relative_to(BUILD_DIR)} missing — prerender truncated (page silently dropped)"
        for page in missing
    )
    pages = [page for page in pages if page.exists()]
    for page in pages:
        failures.extend(check_page(page))

    if failures:
        print("Docs a11y check failed:")
        print("\n".join(f"  {f}" for f in failures))
        return 1

    print(f"Docs a11y OK — {len(pages)} pages checked, contrast AA verified (light + dark)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
