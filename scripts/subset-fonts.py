"""Extract and subset local Source Han Sans SC TTC faces for Windows UI embedding.

Usage (from repository root):
    uv run --with fonttools python scripts/subset-fonts.py

By default reads SourceHanSans-{Regular,Medium,Bold}.ttc from
%LOCALAPPDATA%\\Microsoft\\Windows\\Fonts and writes renamed SIL OFL 1.1
compliant OpenType CFF fonts to assets/fonts/GGYCSansSC-{Regular,Medium,Bold}.otf.
"""

from __future__ import annotations

import argparse
import io
import lzma
import os
import pathlib
from typing import Iterable

from fontTools.subset import Options, Subsetter
from fontTools.ttLib import TTCollection, TTFont

ROOT = pathlib.Path(__file__).resolve().parent.parent
APP_SRC = ROOT / "app" / "src"
OUT_DIR = ROOT / "assets" / "fonts"

NEW_FAMILY = "GGYC Sans SC"
NEW_PS_PREFIX = "GGYCSansSC"
FACE_INDEX = 2

ALLOWED_NAME_IDS = {0, 1, 2, 3, 4, 5, 6, 13, 14, 16, 17}
NAME_LANGS = (0x0409, 0x0804)

# (source filename, weight suffix, expected OS/2 weight, name[1], name[2], name[4], name[16], name[17])
TARGETS = [
    ("SourceHanSans-Regular.ttc", "Regular", 400, NEW_FAMILY, "Regular", NEW_FAMILY, None, None),
    ("SourceHanSans-Medium.ttc", "Medium", 500, f"{NEW_FAMILY} Medium", "Regular", f"{NEW_FAMILY} Medium", NEW_FAMILY, "Medium"),
    ("SourceHanSans-Bold.ttc", "Bold", 700, NEW_FAMILY, "Bold", f"{NEW_FAMILY} Bold", None, None),
]


def default_src_dir() -> pathlib.Path:
    local_app_data = os.environ.get("LOCALAPPDATA")
    if local_app_data:
        return pathlib.Path(local_app_data) / "Microsoft" / "Windows" / "Fonts"
    return pathlib.Path.home() / "AppData" / "Local" / "Microsoft" / "Windows" / "Fonts"


def gb2312_chars(max_zone: int) -> set[str]:
    chars: set[str] = set()
    for hi in range(0xA1, 0xA1 + max_zone):
        for lo in range(0xA1, 0xFF):
            try:
                chars.add(bytes([hi, lo]).decode("gb2312"))
            except UnicodeDecodeError:
                pass
    return chars


def app_source_chars() -> set[str]:
    chars: set[str] = set()
    for path in APP_SRC.rglob("*.rs"):
        for ch in path.read_text(encoding="utf-8"):
            if ord(ch) >= 0x20:
                chars.add(ch)
    return chars


def build_charset() -> set[str]:
    ascii_printable = {chr(c) for c in range(0x20, 0x7F)}
    extra_blocks = (
        list(range(0x2000, 0x2070))  # General Punctuation
        + list(range(0x2190, 0x2200))  # Arrows
        + list(range(0x3000, 0x3040))  # CJK Symbols and Punctuation
        + list(range(0xFF00, 0xFFF0))  # Halfwidth and Fullwidth Forms
    )
    extra = {chr(c) for c in extra_blocks}
    return gb2312_chars(55) | ascii_printable | extra | app_source_chars()


def assert_sc_face(font: TTFont, path: pathlib.Path) -> None:
    name_tbl = font["name"]
    names = [name_tbl.getDebugName(nid) or "" for nid in (1, 16)]
    if not any("Source Han Sans SC" in n for n in names):
        raise AssertionError(f"{path} face[{FACE_INDEX}] is not Source Han Sans SC: {names!r}")


def set_name(name_tbl, name_id: int, value: str, langs: Iterable[int] = NAME_LANGS) -> None:
    name_tbl.removeNames(nameID=name_id)
    for lang in langs:
        name_tbl.setName(value, name_id, 3, 1, lang)


def rename_font(
    font: TTFont,
    weight_label: str,
    name1: str,
    name2: str,
    name4: str,
    name16: str | None,
    name17: str | None,
) -> None:
    name_tbl = font["name"]

    # Capture copyright / version / license before pruning platform/lang records
    copyright_text = next(
        (r.toUnicode() for r in name_tbl.names if r.nameID == 0 and r.langID == 0x0409),
        None,
    )
    version_text = next(
        (r.toUnicode() for r in name_tbl.names if r.nameID == 5 and r.langID == 0x0409),
        "Version 2.005",
    )
    license_text = next(
        (r.toUnicode() for r in name_tbl.names if r.nameID == 13 and r.langID == 0x0409),
        None,
    )
    license_url = next(
        (r.toUnicode() for r in name_tbl.names if r.nameID == 14 and r.langID == 0x0409),
        None,
    )

    # Keep only platformID=3, platEncID=1, allowed IDs and languages
    name_tbl.names = [
        rec
        for rec in name_tbl.names
        if rec.platformID == 3
        and rec.platEncID == 1
        and rec.nameID in ALLOWED_NAME_IDS
        and rec.langID in NAME_LANGS
    ]

    if copyright_text:
        set_name(name_tbl, 0, copyright_text, (0x0409,))
    if license_text:
        set_name(name_tbl, 13, license_text, (0x0409,))
    if license_url:
        set_name(name_tbl, 14, license_url, (0x0409,))
    set_name(name_tbl, 5, version_text, (0x0409,))

    ps_name = f"{NEW_PS_PREFIX}-{weight_label}"
    set_name(name_tbl, 1, name1)
    set_name(name_tbl, 2, name2)
    set_name(name_tbl, 3, f"2.005;GGYC;{ps_name}")
    set_name(name_tbl, 4, name4)
    set_name(name_tbl, 6, ps_name, (0x0409,))

    if name16 is not None and name17 is not None:
        set_name(name_tbl, 16, name16)
        set_name(name_tbl, 17, name17)
    else:
        name_tbl.removeNames(nameID=16)
        name_tbl.removeNames(nameID=17)

    # Update CFF table names
    cff = font["CFF "].cff
    cff.fontNames = [ps_name]
    top_dict = cff.topDictIndex[0]
    top_dict.FamilyName = NEW_FAMILY
    top_dict.FullName = f"{NEW_FAMILY} {weight_label}"

    # Verify RFN compliance (SIL OFL 1.1: Reserved Font Name 'Source')
    forbidden = ("Source", "思源")
    for rec in name_tbl.names:
        if rec.nameID in (0, 13):
            continue
        val = rec.toUnicode()
        for tok in forbidden:
            if tok in val:
                raise AssertionError(f"Forbidden token {tok!r} left in name[{rec.nameID}] lang={hex(rec.langID)}: {val!r}")
    for label, val in [
        ("cff.fontNames[0]", cff.fontNames[0]),
        ("CFF.FamilyName", top_dict.FamilyName),
        ("CFF.FullName", top_dict.FullName),
    ]:
        for tok in forbidden:
            if tok in val:
                raise AssertionError(f"Forbidden token {tok!r} left in {label}: {val!r}")


def main() -> None:
    parser = argparse.ArgumentParser(description="Subset Source Han Sans SC TTC faces for GGYC Windows UI.")
    parser.add_argument("--src-dir", type=pathlib.Path, default=default_src_dir())
    parser.add_argument("--out-dir", type=pathlib.Path, default=OUT_DIR)
    args = parser.parse_args()

    charset = build_charset()
    unicodes = [ord(c) for c in charset]
    print(f"Target Unicode count: {len(unicodes)}")

    args.out_dir.mkdir(parents=True, exist_ok=True)
    total_raw = 0
    total_lzma = 0

    for filename, weight_label, expected_weight, name1, name2, name4, name16, name17 in TARGETS:
        src_path = args.src_dir / filename
        if not src_path.is_file():
            raise FileNotFoundError(f"Missing source font: {src_path}")

        ttc = TTCollection(str(src_path))
        font = ttc.fonts[FACE_INDEX]
        assert_sc_face(font, src_path)

        os2_weight = font["OS/2"].usWeightClass
        if os2_weight != expected_weight:
            raise AssertionError(f"{src_path} face[{FACE_INDEX}] weight {os2_weight} != expected {expected_weight}")

        opts = Options()
        # CRITICAL: do NOT include locl/palt/halt — face[2] already defaults to SC glyphs;
        # including locl pulls JP/KR/TC/HK variants and nearly doubles file size.
        opts.layout_features = ["kern", "liga", "tnum", "pnum"]
        opts.hinting = True
        opts.desubroutinize = False
        opts.name_IDs = sorted(ALLOWED_NAME_IDS)
        opts.name_languages = list(NAME_LANGS)

        subsetter = Subsetter(options=opts)
        subsetter.populate(unicodes=unicodes)
        subsetter.subset(font)

        rename_font(font, weight_label, name1, name2, name4, name16, name17)

        out_path = args.out_dir / f"{NEW_PS_PREFIX}-{weight_label}.otf"
        buf = io.BytesIO()
        font.save(buf)
        data = buf.getvalue()
        out_path.write_bytes(data)

        comp_size = len(lzma.compress(data, preset=6))
        total_raw += len(data)
        total_lzma += comp_size
        print(
            f"Wrote {out_path.relative_to(ROOT)}: "
            f"raw={len(data) / 1024 / 1024:.2f} MB ({len(data)} B), "
            f"lzma={comp_size / 1024 / 1024:.2f} MB, "
            f"glyphs={len(font.getGlyphOrder())}, "
            f"weight={font['OS/2'].usWeightClass}, "
            f"magic={data[:4]!r}"
        )

    print(f"Total: raw={total_raw / 1024 / 1024:.2f} MB, lzma={total_lzma / 1024 / 1024:.2f} MB")


if __name__ == "__main__":
    main()
