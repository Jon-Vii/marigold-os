#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = ["playwright"]
# ///
"""Photograph the page the reader serves over Wi-Fi, as a phone shows it.

The page is read out of fw/src/tasks/wifi.rs, with the site's own shelf on the card.

  uv run --script tools/bake_phone_shelf.py [CHROMIUM]
"""
import pathlib, re, sys
from playwright.sync_api import sync_playwright

ROOT = pathlib.Path(__file__).resolve().parent.parent
BOOKS = ["Alice in Wonderland, Illustrated", "A Christmas Carol", "The Time Machine", "Euclid’s Elements, Book I", "The Golden Touch"]
source = (ROOT / "fw/src/tasks/wifi.rs").read_text()
part = lambda name: "".join(re.findall(r'r##"(.*?)"##', re.search(rf"const {name}: &str = concat!\((.*?)\n\);", source, re.S)[1], re.S))
page = part("SHELF_HEAD_PREFIX") + "XTEINK-X4" + part("SHELF_HEAD_STYLE") + part("SHELF_BODY") + part("SHELF_BODY_AFTER_NAV")

with sync_playwright() as p:
    b = p.chromium.launch(executable_path=sys.argv[1] if len(sys.argv) > 1 else None)
    g = b.new_page(viewport={"width": 360, "height": 590}, device_scale_factor=2)
    def answer(route):
        path = route.request.url.split("local", 1)[1]
        route.fulfill(content_type="text/html" if path == "/" else "text/plain", body=page if path == "/" else "\n".join(f"B|{i}.EPU|{t}" for i, t in enumerate(BOOKS)) if path == "/list" else "")
    g.route("**/*", answer); g.goto("http://marigold.local/"); g.wait_for_selector("a.del")
    g.screenshot(path=ROOT / "site/shared/art/phone-shelf.png")
