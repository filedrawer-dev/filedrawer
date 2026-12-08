"""Tests for bin/site-images that open no browser: the committed images are the
ones it writes, and --check names a stale one. Rendering a PNG is the tool's own
job, run by hand (its docstring)."""

import importlib.machinery
import importlib.util
import shutil
import struct
import zlib
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
SCRIPT = REPO / "bin" / "site-images"
STATIC = REPO / "crates/server/static"
loader = importlib.machinery.SourceFileLoader("site_images", str(SCRIPT))
spec = importlib.util.spec_from_loader("site_images", loader)
site_images = importlib.util.module_from_spec(spec)
loader.exec_module(site_images)


def copy_of_static(tmp_path):
    static = tmp_path / "static"
    shutil.copytree(STATIC, static)
    return static


def test_the_committed_images_are_what_the_script_writes(capsys):
    assert site_images.main(["--check"]) == 0, capsys.readouterr().out


def test_check_names_a_changed_svg_a_stale_png_and_a_missing_one(tmp_path, capsys):
    static = copy_of_static(tmp_path)
    (static / "logo.svg").write_text("<svg/>")
    # A PNG rendered from another drawing: its recorded hash is that drawing's.
    null = static / "preview" / "null.png"
    null.write_bytes((static / "preview" / "effect.png").read_bytes())
    (static / "logo-180.png").unlink()
    assert site_images.main(["--check", "--static", str(static)]) == 1
    assert capsys.readouterr().out.splitlines() == [
        "site-images: logo.svg isn't what bin/site-images writes: run bin/site-images",
        "site-images: logo-180.png is missing: run bin/site-images",
        "site-images: preview/null.png wasn't rendered from its current SVG:"
        " run bin/site-images",
    ]


def test_the_phones_icon_is_the_logo_with_square_corners():
    png = (STATIC / "logo-180.png").read_bytes()
    square = site_images.logo(corner=0)
    assert site_images.recorded_hash(png) == site_images.source_hash(square)
    assert 'rx="0" fill="#59616a"' in square
    assert site_images.recorded_hash(b"not a png") is None


def test_the_recorded_hash_goes_after_the_header_and_keeps_every_chunk():
    # One pixel, as Chromium writes a PNG: signature, IHDR, IDAT, IEND.
    def chunk(kind, data):
        return (
            struct.pack(">I", len(data))
            + kind
            + data
            + struct.pack(">I", zlib.crc32(kind + data))
        )

    png = (
        site_images.PNG_SIGNATURE
        + chunk(b"IHDR", struct.pack(">IIBBBBB", 1, 1, 8, 2, 0, 0, 0))
        + chunk(b"IDAT", zlib.compress(b"\0\0\0\0"))
        + chunk(b"IEND", b"")
    )
    marked = site_images.with_hash(png, "abc")
    assert [kind for kind, _ in site_images.chunks(marked)] == [
        b"IHDR",
        b"tEXt",
        b"IDAT",
        b"IEND",
    ]
    assert site_images.recorded_hash(marked) == "abc"
    assert site_images.recorded_hash(png) is None


def test_a_png_cut_short_records_no_hash():
    png = (STATIC / "logo-180.png").read_bytes()
    assert site_images.recorded_hash(png[:14]) is None


def test_the_colors_are_the_stylesheets_and_the_sentence_the_home_pages():
    css = (STATIC / "site.css").read_text()
    light = css[: css.index("prefers-color-scheme: dark")]
    for name, token in {
        "STEEL": "steel",
        "CARD": "card",
        "INK": "ink",
        "DIM": "dim",
        "BRASS": "brass",
        "PLATE": "plate",
        "PLATEHI": "platehi",
        "RED": "red",
        "BLUE": "blue",
        "INC": "inc",
        "EFF": "eff",
    }.items():
        assert f"--{token}: {getattr(site_images, name)};" in light, name
    home = (REPO / "crates/server/templates/home.html").read_text()
    assert " ".join(site_images.README) in home


def test_each_card_shows_the_site_name_the_address_and_only_its_own_stamp():
    words = {name: stamp[0] for name, stamp in site_images.STAMPS.items() if stamp}
    for name in site_images.STAMPS:
        drawing = site_images.card(name)
        assert ">FILE DRAWER<" in drawing and ">filedrawer.dev<" in drawing
        for other, word in words.items():
            assert (f">{word}<" in drawing) == (other == name), (name, word)
