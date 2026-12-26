# The site

`index.html` is the page and `fonts.html` the Font Studio.
`.github/workflows/pages.yml` publishes them to GitHub Pages.

One reader, drawn in 3D (`shared/solid.js`) and running the firmware
(`shared/reader.js`), stays in view while the page scrolls. `shared/tour.js` puts
the firmware on the screen each scene is about; the scenes are listed in the script
at the end of `index.html`. A click brings the reader to the middle
(`shared/centre.js`).

`tools/build_site.sh OUT_DIR` assembles what would be published: these two pages,
the files they use, fresh WebAssembly and the latest release's firmware, with its
version and sizes filled in. Installing and the firmware downloads only work in
that copy. `vendor` and the manifests are links into `web/`. `share.png` is the
opening at 1200 by 630.

## Running it

```sh
cd tools/web-emulator
cargo build --target wasm32-unknown-unknown --release
cp target/wasm32-unknown-unknown/release/x4_web_emulator.wasm ../../site/shared/
cargo build --target wasm32-unknown-unknown --release --features device-x3
cp target/wasm32-unknown-unknown/release/x4_web_emulator.wasm ../../site/shared/x3_web_emulator.wasm
cd ../../site && python3 -m http.server 8080
```

The reader opens on Home with *The Golden Touch* (Hawthorne, pictures by Walter Crane; `tools/paint_site_art.py golden_touch`).
`tools/make_site_books.py` makes *Alice* with Tenniel's engravings, which takes the built-in Alice's place on the
shelf, and `byrne.jpg`, a leaf of Oliver Byrne's Euclid of 1847. `tools/make_euclid.py` makes the book itself: all
48 propositions of Book I, each shape a picture in its sentence. Its text and drawings come from Sergey Slyusarev's
[byrne-euclid](https://github.com/jemmybutton/byrne-euclid), so `euclid.epub` is CC BY-SA 4.0 and credits it on its
last page; the initials are cut from the 1847 printing.
Everything else is in the public domain, from Project Gutenberg and the Internet Archive.
`tools/bake_phone_shelf.py` photographs the page the reader serves to a phone.
`tools/paint_site_art.py` also paints the marigolds in `shared/art/paint`.
