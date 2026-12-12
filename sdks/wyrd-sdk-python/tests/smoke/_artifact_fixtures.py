"""Tiny real-byte fixtures for all 13 Artifact formats and a 4-dialect provider mock.

Every fixture carries its expected fact exclusively inside its file bytes —
never in filenames, Card metadata, prompts, or duplicate sources. Image
fixtures render high-contrast legible tokens for both offline pixel-matching
verification and live vision models. HTML includes a decoy script tag to prove
text/structure extraction does not execute scripts.
"""

from __future__ import annotations

import base64
import hashlib
import io
import json
import re
import threading
import zipfile
from collections.abc import Generator
from contextlib import contextmanager
from dataclasses import dataclass, field
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any, Literal

from PIL import Image, ImageDraw, ImageFont

ReadKind = Literal["image", "table", "text"]
Dialect = Literal[
    "openai_chat",
    "openai_responses",
    "anthropic_messages",
    "gemini_generate_content",
]

ALL_DIALECTS: tuple[Dialect, ...] = (
    "openai_chat",
    "openai_responses",
    "anthropic_messages",
    "gemini_generate_content",
)

CONTROLS: list[str] = ["wyrd_search_tools", "wyrd_describe_tool", "wyrd_tool"]
FACT_PATTERN = re.compile(r"SIG-\d{3}")


@dataclass(frozen=True)
class ArtifactFixtureSpec:
    """One supported Artifact format and its independent expected fact."""

    fmt: str
    filename: str
    read_kinds: tuple[ReadKind, ...]
    expected_fact: str
    content_bytes: bytes
    expected_mime_after_open: str | None = None
    decoy_text: str | None = None

    @property
    def sha256(self) -> str:
        """Hex SHA-256 digest of the original uploaded file bytes."""
        return hashlib.sha256(self.content_bytes).hexdigest()


def _load_font(size: int) -> ImageFont.ImageFont | ImageFont.FreeTypeFont:
    """Return a crisp default font at ``size`` pixels."""
    try:
        return ImageFont.load_default(size=size)
    except TypeError:
        return ImageFont.load_default()


_BAND_CELLS = 16
_BAND_X_START = 0.10
_BAND_X_END = 0.90
_BAND_Y_TOP = 0.76
_BAND_Y_BOTTOM = 0.90


def _encode_fact_bits(label: str) -> list[int]:
    """Encode a ``SIG-###`` fact into 16 visual marker bits with sentinels and checksum."""
    match = FACT_PATTERN.fullmatch(label)
    if match is None:
        raise ValueError(f"visual marker requires SIG-### label, got {label!r}")
    value = int(label[4:])
    data_bits = [(value >> shift) & 1 for shift in range(9, -1, -1)]
    checksum = (value % 4) ^ 0b10
    check_bits = [(checksum >> 1) & 1, checksum & 1]
    return [1, 0, *data_bits, *check_bits, 0, 1]


def _render_label_image(label: str, *, width: int = 200, height: int = 72) -> Image.Image:
    """Render high-contrast black text and a visual marker band on a white canvas."""
    img = Image.new("RGB", (width, height), (255, 255, 255))
    draw = ImageDraw.Draw(img)
    font = _load_font(30)
    draw.rectangle([(2, 2), (width - 3, height - 3)], outline=(0, 0, 0), width=2)
    draw.text((22, 10), label, fill=(0, 0, 0), font=font)

    bits = _encode_fact_bits(label)
    cell_width = (_BAND_X_END - _BAND_X_START) / _BAND_CELLS
    y0 = round(_BAND_Y_TOP * height)
    y1 = round(_BAND_Y_BOTTOM * height)
    for idx, bit in enumerate(bits):
        if bit:
            x0 = round((_BAND_X_START + idx * cell_width) * width)
            x1 = round((_BAND_X_START + (idx + 1) * cell_width) * width)
            draw.rectangle([(x0, y0), (x1 - 1, y1 - 1)], fill=(0, 0, 0))
    return img


def _encode_image(img: Image.Image, fmt: str) -> bytes:
    buf = io.BytesIO()
    if fmt == "JPEG":
        img.convert("RGB").save(buf, format="JPEG", quality=95)
    elif fmt == "GIF":
        img.convert("P", palette=Image.Palette.ADAPTIVE).save(buf, format="GIF")
    elif fmt == "TIFF":
        img.convert("RGB").save(buf, format="TIFF")
    else:
        img.save(buf, format="PNG")
    return buf.getvalue()


def _build_pdf(text: str) -> bytes:
    """Build a tiny valid single-page PDF with Type1 Courier text and visual marker band.

    Both text extraction (``lopdf``) and page image rendering produce the exact
    ``text`` string and visual marker pixels cleanly without external PDF libraries.
    """
    page_w = 240.0
    page_h = 100.0
    escaped = text.replace("\\", "\\\\").replace("(", "\\(").replace(")", "\\)")

    bits = _encode_fact_bits(text)
    cell_w = (_BAND_X_END - _BAND_X_START) * page_w / _BAND_CELLS
    # PDF origin is bottom-left (y increases upward), matching top-down _BAND_Y_TOP.._BAND_Y_BOTTOM.
    band_y = (1.0 - _BAND_Y_BOTTOM) * page_h
    band_h = (_BAND_Y_BOTTOM - _BAND_Y_TOP) * page_h
    bar_ops = "\n".join(
        f"0 0 0 rg {_BAND_X_START * page_w + idx * cell_w:.2f} {band_y:.2f} "
        f"{cell_w:.2f} {band_h:.2f} re f"
        for idx, bit in enumerate(bits)
        if bit
    )
    stream = (
        f"q 1 1 1 rg 0 0 {page_w:.0f} {page_h:.0f} re f Q\n"
        f"BT /F1 28 Tf 0 0 0 rg 36 46 Td ({escaped}) Tj ET\n"
        f"q\n{bar_ops}\nQ\n"
    ).encode("ascii")

    objects: list[bytes] = [
        b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n",
        b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n",
        (
            b"3 0 obj\n"
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 240 100] "
            b"/Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>\n"
            b"endobj\n"
        ),
        b"4 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Courier-Bold >>\nendobj\n",
        (
            f"5 0 obj\n<< /Length {len(stream)} >>\nstream\n".encode("ascii")
            + stream
            + b"endstream\nendobj\n"
        ),
    ]

    out = bytearray(b"%PDF-1.4\n")
    offsets: list[int] = [0]
    for obj in objects:
        offsets.append(len(out))
        out.extend(obj)
    xref_pos = len(out)
    out.extend(f"xref\n0 {len(offsets)}\n".encode("ascii"))
    out.extend(b"0000000000 65535 f \n")
    for offset in offsets[1:]:
        out.extend(f"{offset:010d} 00000 n \n".encode("ascii"))
    out.extend(
        f"trailer\n<< /Size {len(offsets)} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n".encode(
            "ascii"
        )
    )
    return bytes(out)


def _build_ooxml(parts: list[tuple[str, str]]) -> bytes:
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, mode="w", compression=zipfile.ZIP_STORED) as zf:
        for name, body in parts:
            zf.writestr(name, body.encode("utf-8"))
    return buf.getvalue()


def _build_xlsx(fact: str) -> bytes:
    ns = (
        'xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" '
        'xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"'
    )
    return _build_ooxml(
        [
            (
                "[Content_Types].xml",
                '<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">'
                '<Default Extension="xml" ContentType="application/xml"/>'
                '<Override PartName="/xl/workbook.xml" '
                'ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>'
                "</Types>",
            ),
            (
                "_rels/.rels",
                '<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">'
                '<Relationship Id="rId1" '
                'Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" '
                'Target="xl/workbook.xml"/></Relationships>',
            ),
            (
                "xl/workbook.xml",
                f"<workbook {ns}><sheets>"
                f'<sheet name="Metrics" sheetId="1" r:id="rId1"/>'
                f"</sheets></workbook>",
            ),
            (
                "xl/_rels/workbook.xml.rels",
                '<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">'
                '<Relationship Id="rId1" '
                'Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" '
                'Target="worksheets/sheet1.xml"/></Relationships>',
            ),
            (
                "xl/worksheets/sheet1.xml",
                f"<worksheet {ns}><sheetData>"
                '<row r="1">'
                '<c r="A1" t="inlineStr"><is><t>item</t></is></c>'
                '<c r="B1" t="inlineStr"><is><t>code</t></is></c>'
                '<c r="C1" t="inlineStr"><is><t>score</t></is></c>'
                "</row>"
                '<row r="2">'
                '<c r="A2" t="inlineStr"><is><t>alpha</t></is></c>'
                f'<c r="B2" t="inlineStr"><is><t>{fact}</t></is></c>'
                '<c r="C2"><v>94</v></c>'
                "</row>"
                "</sheetData></worksheet>",
            ),
        ]
    )


def _build_docx(fact: str) -> bytes:
    return _build_ooxml(
        [
            (
                "word/document.xml",
                '<w:document xmlns:w="w"><w:body>'
                '<w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr>'
                "<w:r><w:t>Verification Summary</w:t></w:r></w:p>"
                f"<w:p><w:r><w:t>Observed code {fact} in document body.</w:t></w:r></w:p>"
                "</w:body></w:document>",
            )
        ]
    )


def _build_pptx(fact: str) -> bytes:
    p = 'xmlns:p="p" xmlns:a="a" xmlns:r="r"'
    return _build_ooxml(
        [
            (
                "ppt/presentation.xml",
                f"<p:presentation {p}><p:sldIdLst>"
                f'<p:sldId id="256" r:id="rId1"/>'
                f"</p:sldIdLst></p:presentation>",
            ),
            (
                "ppt/_rels/presentation.xml.rels",
                '<Relationships><Relationship Id="rId1" Target="slides/slide1.xml"/></Relationships>',
            ),
            (
                "ppt/slides/slide1.xml",
                f"<p:sld {p}><p:cSld><p:spTree>"
                '<p:sp><p:nvSpPr><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr>'
                "<p:txBody><a:p><a:r><a:t>Release Check</a:t></a:r></a:p></p:txBody></p:sp>"
                "<p:sp><p:nvSpPr><p:nvPr/></p:nvSpPr>"
                f"<p:txBody><a:p><a:r><a:t>Observed code {fact} on slide one.</a:t></a:r></a:p></p:txBody></p:sp>"
                "</p:spTree></p:cSld></p:sld>",
            ),
        ]
    )


def build_all_fixtures() -> dict[str, ArtifactFixtureSpec]:
    """Construct tiny valid real-byte fixtures for all 13 supported Artifact formats."""
    png_bytes = _encode_image(_render_label_image("SIG-417"), "PNG")
    jpeg_bytes = _encode_image(_render_label_image("SIG-528"), "JPEG")
    gif_bytes = _encode_image(_render_label_image("SIG-639"), "GIF")
    tiff_bytes = _encode_image(_render_label_image("SIG-741"), "TIFF")
    pdf_bytes = _build_pdf("SIG-852")

    csv_bytes = b"item,code,score\nalpha,SIG-204,91\nbeta,OTHER-000,12\n"
    xlsx_bytes = _build_xlsx("SIG-315")
    txt_bytes = b"Summary line one.\nObserved code SIG-109 in plain text.\n"
    md_bytes = b"# Inspection Note\n\n- Observed code: `SIG-218`\n"
    json_bytes = (json.dumps({"status": "ready", "marker": "SIG-327"}, indent=2) + "\n").encode(
        "utf-8"
    )
    html_bytes = (
        b"<!doctype html>\n"
        b"<html>\n"
        b"<head><title>Inspection</title>"
        b'<script>window.__decoy = "SCRIPT-DECOY";</script>'
        b"</head>\n"
        b"<body><main><h1>Status</h1><p>Observed code SIG-436 in markup.</p></main></body>\n"
        b"</html>\n"
    )
    docx_bytes = _build_docx("SIG-545")
    pptx_bytes = _build_pptx("SIG-654")

    specs = [
        ArtifactFixtureSpec("png", "sample.png", ("image",), "SIG-417", png_bytes, "image/png"),
        ArtifactFixtureSpec("jpeg", "sample.jpg", ("image",), "SIG-528", jpeg_bytes, "image/jpeg"),
        ArtifactFixtureSpec("gif", "sample.gif", ("image",), "SIG-639", gif_bytes, "image/png"),
        ArtifactFixtureSpec("tiff", "sample.tif", ("image",), "SIG-741", tiff_bytes, "image/png"),
        ArtifactFixtureSpec(
            "pdf", "sample.pdf", ("image", "text"), "SIG-852", pdf_bytes, "image/png"
        ),
        ArtifactFixtureSpec("csv", "sample.csv", ("table", "text"), "SIG-204", csv_bytes),
        ArtifactFixtureSpec("xlsx", "sample.xlsx", ("table", "text"), "SIG-315", xlsx_bytes),
        ArtifactFixtureSpec("txt", "sample.txt", ("text",), "SIG-109", txt_bytes),
        ArtifactFixtureSpec("md", "sample.md", ("text",), "SIG-218", md_bytes),
        ArtifactFixtureSpec("json", "sample.json", ("text",), "SIG-327", json_bytes),
        ArtifactFixtureSpec(
            "html",
            "sample.html",
            ("text",),
            "SIG-436",
            html_bytes,
            decoy_text="SCRIPT-DECOY",
        ),
        ArtifactFixtureSpec("docx", "sample.docx", ("text",), "SIG-545", docx_bytes),
        ArtifactFixtureSpec("pptx", "sample.pptx", ("text",), "SIG-654", pptx_bytes),
    ]
    return {spec.fmt: spec for spec in specs}


ALL_FIXTURES: dict[str, ArtifactFixtureSpec] = build_all_fixtures()
ALL_CASES: tuple[tuple[str, ReadKind], ...] = tuple(
    (spec.fmt, rk) for spec in ALL_FIXTURES.values() for rk in spec.read_kinds
)


def _image_signature(raw: bytes) -> tuple[int, int, list[int]]:
    """Decode ``raw`` image bytes and return ``(width, height, 64x24 grayscale pixels)``."""
    with Image.open(io.BytesIO(raw)) as img:
        width, height = img.size
        thumb = img.convert("L").resize((64, 24), Image.Resampling.BILINEAR)
        return width, height, list(thumb.tobytes())


def _decode_visual_fact(raw: bytes) -> str | None:
    """Decode the ``SIG-###`` fact directly from the rendered visual marker band pixels."""
    with Image.open(io.BytesIO(raw)) as img:
        gray = img.convert("L")
        width, height = gray.size
        if width < 32 or height < 24:
            return None

        # Verify the upper text region actually contains visible dark ink on a light background.
        text_box = gray.crop(
            (
                int(width * 0.05),
                int(height * 0.05),
                int(width * 0.95),
                int(height * 0.72),
            )
        )
        text_pixels = list(text_box.tobytes())
        if not text_pixels:
            return None
        dark_ratio = sum(1 for p in text_pixels if p < 140) / len(text_pixels)
        light_ratio = sum(1 for p in text_pixels if p > 210) / len(text_pixels)
        if dark_ratio < 0.01 or light_ratio < 0.50:
            return None

        cell_w = (_BAND_X_END - _BAND_X_START) / _BAND_CELLS
        y0 = _BAND_Y_TOP * height
        y1 = _BAND_Y_BOTTOM * height
        margin_y = (y1 - y0) * 0.30
        sample_y0 = max(0, int(y0 + margin_y))
        sample_y1 = min(height, max(sample_y0 + 1, int(y1 - margin_y)))

        bits: list[int] = []
        for idx in range(_BAND_CELLS):
            x0 = (_BAND_X_START + idx * cell_w) * width
            x1 = (_BAND_X_START + (idx + 1) * cell_w) * width
            margin_x = (x1 - x0) * 0.30
            sample_x0 = max(0, int(x0 + margin_x))
            sample_x1 = min(width, max(sample_x0 + 1, int(x1 - margin_x)))
            cell_bytes = gray.crop((sample_x0, sample_y0, sample_x1, sample_y1)).tobytes()
            if not cell_bytes:
                return None
            mean_luma = sum(cell_bytes) / len(cell_bytes)
            if mean_luma < 80.0:
                bits.append(1)
            elif mean_luma > 175.0:
                bits.append(0)
            else:
                return None

    if bits[0] != 1 or bits[1] != 0 or bits[14] != 0 or bits[15] != 1:
        return None
    value = 0
    for bit in bits[2:12]:
        value = (value << 1) | bit
    if value > 999:
        return None
    checksum = (bits[12] << 1) | bits[13]
    if checksum != ((value % 4) ^ 0b10):
        return None
    return f"SIG-{value:03d}"


def _match_image_fact(delivered_bytes: bytes, fixture: ArtifactFixtureSpec) -> str | None:
    """Verify ``delivered_bytes`` are real rendered pixels matching ``fixture``.

    Decodes the ``SIG-###`` visual marker band directly from rendered pixels for
    every image format (including rendered PDF pages) so a wrong-content image
    such as ``SIG-999`` is always rejected. For raster formats (PNG/JPEG/GIF/TIFF),
    also verifies full-resolution pixel agreement and text-region dark-ink IoU
    against the fixture image.
    """
    width, height, _ = _image_signature(delivered_bytes)
    if width <= 0 or height <= 0:
        return None

    decoded_fact = _decode_visual_fact(delivered_bytes)
    if decoded_fact is None or decoded_fact != fixture.expected_fact:
        return None

    if fixture.fmt == "pdf":
        # Rendered PDF page (240x100 pt aspect ratio 2.4:1).
        aspect = width / height
        if not (2.0 <= aspect <= 2.8):
            return None
        return decoded_fact

    with (
        Image.open(io.BytesIO(delivered_bytes)) as delivered_img,
        Image.open(io.BytesIO(fixture.content_bytes)) as expected_img,
    ):
        if delivered_img.size != expected_img.size:
            return None
        d_gray = delivered_img.convert("L")
        e_gray = expected_img.convert("L")
        d_pixels = d_gray.tobytes()
        e_pixels = e_gray.tobytes()
        mean_diff = sum(abs(a - b) for a, b in zip(d_pixels, e_pixels, strict=True)) / len(d_pixels)
        if mean_diff > 5.0:
            return None

        # Verify text-region ink agreement so altering text pixels while keeping
        # the bottom marker band is also rejected.
        text_rect = (
            int(width * 0.05),
            int(height * 0.05),
            int(width * 0.95),
            int(height * 0.72),
        )
        d_text = d_gray.crop(text_rect).tobytes()
        e_text = e_gray.crop(text_rect).tobytes()
        intersection = sum(1 for a, b in zip(d_text, e_text, strict=True) if a < 140 and b < 140)
        union = sum(1 for a, b in zip(d_text, e_text, strict=True) if a < 140 or b < 140)
        if union == 0 or (intersection / union) < 0.95:
            return None

    return decoded_fact


@dataclass
class MockDelivery:
    """One recorded upstream HTTP request received by ``ArtifactMockReceiver``."""

    dialect: Dialect
    path: str
    headers: dict[str, str]
    body: dict[str, Any]


@dataclass
class ArtifactMockReceiver:
    """Records all 4-dialect requests and validates delivered content before answering."""

    url: str
    active_fixture: ArtifactFixtureSpec | None = None
    deliveries: list[MockDelivery] = field(default_factory=list)
    _lock: threading.Lock = field(default_factory=threading.Lock)

    def record(self, delivery: MockDelivery) -> None:
        with self._lock:
            self.deliveries.append(delivery)

    def clear(self) -> None:
        with self._lock:
            self.deliveries.clear()


def _parse_prompt_target(prompt_text: str) -> tuple[dict[str, str], ReadKind]:
    """Extract target Artifact Card ref and requested read_kind from the agent prompt."""
    card_match = re.search(
        r"ARTIFACT_CARD=([^\s/]+)/([^\s@]+)@([^\s,;]+)",
        prompt_text,
    )
    kind_match = re.search(r"READ_KIND=(image|table|text)", prompt_text)
    if not card_match or not kind_match:
        raise ValueError(f"prompt missing ARTIFACT_CARD or READ_KIND: {prompt_text!r}")
    kind_name, name, version = card_match.groups()
    version = version.rstrip(".")
    raw_kind = kind_match.group(1)
    read_kind: ReadKind
    if raw_kind == "image":
        read_kind = "image"
    elif raw_kind == "table":
        read_kind = "table"
    elif raw_kind == "text":
        read_kind = "text"
    else:
        raise ValueError(f"unsupported read_kind: {raw_kind!r}")
    return {"kind": kind_name, "name": name, "version": version}, read_kind


def _extract_media_from_data_url(url: str) -> tuple[str, bytes] | None:
    if not url.startswith("data:") or ";base64," not in url:
        return None
    header, b64 = url.split(";base64,", 1)
    mime = header[len("data:") :]
    return mime, base64.b64decode(b64)


def _extract_turn_state(
    dialect: Dialect, body: dict[str, Any]
) -> tuple[list[str], str, list[dict[str, Any]], list[tuple[str, bytes]]]:
    """Return ``(declared_tools, prompt_text, parsed_tool_results, delivered_images)``."""
    declared_tools: list[str] = []
    prompt_parts: list[str] = []
    tool_results: list[dict[str, Any]] = []
    images: list[tuple[str, bytes]] = []

    if dialect == "openai_chat":
        declared_tools = [t["function"]["name"] for t in body.get("tools", [])]
        for msg in body.get("messages", []):
            role = msg.get("role")
            content = msg.get("content")
            if role in ("system", "developer", "user"):
                if isinstance(content, str):
                    prompt_parts.append(content)
                elif isinstance(content, list):
                    for part in content:
                        if part.get("type") == "text":
                            prompt_parts.append(part.get("text", ""))
                        elif part.get("type") == "image_url":
                            decoded = _extract_media_from_data_url(
                                part.get("image_url", {}).get("url", "")
                            )
                            if decoded:
                                images.append(decoded)
            elif role == "tool" and isinstance(content, str):
                tool_results.append(json.loads(content))

    elif dialect == "openai_responses":
        declared_tools = [t["name"] for t in body.get("tools", [])]
        if isinstance(body.get("instructions"), str):
            prompt_parts.append(body["instructions"])
        for item in body.get("input", []):
            item_type = item.get("type")
            if item.get("role") == "user" or item_type == "message":
                content = item.get("content")
                if isinstance(content, str):
                    prompt_parts.append(content)
                elif isinstance(content, list):
                    for part in content:
                        if part.get("type") in ("input_text", "text"):
                            prompt_parts.append(part.get("text", ""))
                        elif part.get("type") == "input_image":
                            decoded = _extract_media_from_data_url(part.get("image_url", ""))
                            if decoded:
                                images.append(decoded)
            elif item_type == "function_call_output":
                output = item.get("output")
                if isinstance(output, str):
                    tool_results.append(json.loads(output))
                elif isinstance(output, list):
                    for part in output:
                        if part.get("type") == "input_text":
                            tool_results.append(json.loads(part["text"]))
                        elif part.get("type") == "input_image":
                            decoded = _extract_media_from_data_url(part.get("image_url", ""))
                            if decoded:
                                images.append(decoded)

    elif dialect == "anthropic_messages":
        declared_tools = [t["name"] for t in body.get("tools", [])]
        system = body.get("system")
        if isinstance(system, str):
            prompt_parts.append(system)
        elif isinstance(system, list):
            for part in system:
                if isinstance(part, dict) and part.get("type") == "text":
                    prompt_parts.append(part.get("text", ""))
        for msg in body.get("messages", []):
            content = msg.get("content")
            if isinstance(content, str):
                prompt_parts.append(content)
            elif isinstance(content, list):
                for block in content:
                    btype = block.get("type")
                    if btype == "text":
                        prompt_parts.append(block.get("text", ""))
                    elif btype == "tool_result":
                        tr_content = block.get("content")
                        if isinstance(tr_content, str):
                            tool_results.append(json.loads(tr_content))
                        elif isinstance(tr_content, list):
                            for sub in tr_content:
                                if sub.get("type") == "text":
                                    tool_results.append(json.loads(sub["text"]))
                                elif sub.get("type") == "image":
                                    src = sub.get("source", {})
                                    if src.get("type") == "base64":
                                        images.append(
                                            (
                                                src["media_type"],
                                                base64.b64decode(src["data"]),
                                            )
                                        )

    elif dialect == "gemini_generate_content":
        for tool in body.get("tools", []):
            decls = tool.get("function_declarations") or tool.get("functionDeclarations") or []
            declared_tools.extend(d["name"] for d in decls)
        sys_inst = body.get("system_instruction") or body.get("systemInstruction") or {}
        for part in sys_inst.get("parts", []):
            if "text" in part:
                prompt_parts.append(part["text"])
        for content in body.get("contents", []):
            for part in content.get("parts", []):
                if "text" in part:
                    prompt_parts.append(part["text"])
                fn_resp = part.get("function_response") or part.get("functionResponse")
                if fn_resp:
                    resp = fn_resp.get("response", {})
                    if isinstance(resp, dict) and "content" in resp:
                        raw_content = resp["content"]
                        tool_results.append(
                            json.loads(raw_content) if isinstance(raw_content, str) else raw_content
                        )
                    elif (
                        isinstance(resp, dict)
                        and "result" in resp
                        and isinstance(resp["result"], dict)
                    ):
                        tool_results.append(resp["result"])
                    elif isinstance(resp, dict):
                        tool_results.append(resp)
                    for nested in fn_resp.get("parts") or []:
                        nested_inline = nested.get("inline_data") or nested.get("inlineData")
                        if nested_inline:
                            mime = (
                                nested_inline.get("mime_type")
                                or nested_inline.get("mimeType")
                                or ""
                            )
                            images.append((mime, base64.b64decode(nested_inline["data"])))
                inline = part.get("inline_data") or part.get("inlineData")
                if inline:
                    mime = inline.get("mime_type") or inline.get("mimeType") or ""
                    images.append((mime, base64.b64decode(inline["data"])))

    return declared_tools, "\n".join(prompt_parts), tool_results, images


def _decide_next_action(
    dialect: Dialect,
    body: dict[str, Any],
    fixture: ArtifactFixtureSpec | None,
) -> tuple[str, Any]:
    """Return ``("tool_calls", [(name, args), ...])`` or ``("verdict", verdict_dict)``."""
    declared_tools, prompt_text, results, images = _extract_turn_state(dialect, body)
    if declared_tools != CONTROLS:
        return (
            "verdict",
            {
                "outcome": "failed",
                "reason": f"expected compact controls {CONTROLS}, got {declared_tools}",
                "citations": [],
            },
        )

    card_ref, read_kind = _parse_prompt_target(prompt_text)

    # Step 1: discover tools via wyrd_search_tools.
    if len(results) == 0:
        return (
            "tool_calls",
            [("wyrd_search_tools", {"query": "artifacts", "limit": 20})],
        )

    # Step 2: describe artifacts.list_files, artifacts.download, artifacts.open.
    if len(results) == 1:
        found_names = {entry["tool"] for entry in results[0].get("tools", [])}
        required = {"artifacts.list_files", "artifacts.download", "artifacts.open"}
        if not required <= found_names:
            return (
                "verdict",
                {
                    "outcome": "failed",
                    "reason": f"missing artifact tools in search result: {sorted(found_names)}",
                    "citations": [],
                },
            )
        return (
            "tool_calls",
            [
                ("wyrd_describe_tool", {"tool": "artifacts.list_files"}),
                ("wyrd_describe_tool", {"tool": "artifacts.download"}),
                ("wyrd_describe_tool", {"tool": "artifacts.open"}),
            ],
        )

    # Step 3: invoke artifacts.list_files on the uploaded Artifact Card.
    if len(results) == 4:
        return (
            "tool_calls",
            [
                (
                    "wyrd_tool",
                    {"tool": "artifacts.list_files", "arguments": {"card": card_ref}},
                )
            ],
        )

    # Step 4: invoke artifacts.download to /work/inspected/<basename>.
    if len(results) == 5:
        files = results[4].get("files", [])
        if not files:
            return (
                "verdict",
                {
                    "outcome": "failed",
                    "reason": f"artifacts.list_files returned no files: {results[4]}",
                    "citations": [],
                },
            )
        file_path = files[0]["path"]
        basename = file_path.rsplit("/", 1)[-1]
        return (
            "tool_calls",
            [
                (
                    "wyrd_tool",
                    {
                        "tool": "artifacts.download",
                        "arguments": {
                            "card": card_ref,
                            "path": file_path,
                            "destination": f"/work/inspected/{basename}",
                        },
                    },
                )
            ],
        )

    # Step 5: invoke artifacts.open on the returned /work path with selected read_kind.
    if len(results) == 6:
        downloaded = results[5]
        work_path = downloaded.get("path")
        if not work_path or not str(work_path).startswith("/work/"):
            return (
                "verdict",
                {
                    "outcome": "failed",
                    "reason": f"artifacts.download returned invalid path: {downloaded}",
                    "citations": [],
                },
            )
        return (
            "tool_calls",
            [
                (
                    "wyrd_tool",
                    {
                        "tool": "artifacts.open",
                        "arguments": {
                            "source": {"workspace": {"path": work_path}},
                            "selection": {read_kind: {}},
                        },
                    },
                )
            ],
        )

    # Step 6: validate actual delivered content and tool/source continuity, then answer.
    downloaded = results[5]
    opened = results[6]
    if opened.get("source") != {"workspace": {"path": downloaded.get("path")}}:
        return (
            "verdict",
            {
                "outcome": "failed",
                "reason": "workspace source continuity mismatch between download and open",
                "citations": [],
            },
        )
    original = opened.get("original") or {}
    if original.get("path") != downloaded.get("artifact_path") or (
        original.get("card", {}).get("uid") != downloaded.get("card", {}).get("uid")
    ):
        return (
            "verdict",
            {
                "outcome": "failed",
                "reason": "original Artifact continuity mismatch between download and open",
                "citations": [],
            },
        )
    if opened.get("sha256") != downloaded.get("sha256"):
        return (
            "verdict",
            {
                "outcome": "failed",
                "reason": "sha256 mismatch between download and open",
                "citations": [],
            },
        )

    content = opened.get("content", {})
    if read_kind == "image":
        img_meta = content.get("image")
        if not img_meta or not images:
            return (
                "verdict",
                {
                    "outcome": "failed",
                    "reason": "image read_kind did not deliver native image media to model",
                    "citations": [],
                },
            )
        mime, raw_bytes = images[-1]
        if mime != img_meta.get("mime_type"):
            return (
                "verdict",
                {
                    "outcome": "failed",
                    "reason": f"delivered image mime {mime!r} != reported {img_meta.get('mime_type')!r}",
                    "citations": [],
                },
            )
        width, height, _ = _image_signature(raw_bytes)
        if (width, height) != (img_meta.get("width"), img_meta.get("height")):
            return (
                "verdict",
                {
                    "outcome": "failed",
                    "reason": (
                        f"delivered image dimensions {(width, height)} != "
                        f"reported {(img_meta.get('width'), img_meta.get('height'))}"
                    ),
                    "citations": [],
                },
            )
        if fixture is None:
            return (
                "verdict",
                {
                    "outcome": "failed",
                    "reason": "no active fixture configured on mock receiver",
                    "citations": [],
                },
            )
        fact = _match_image_fact(raw_bytes, fixture)
        if fact is None:
            return (
                "verdict",
                {
                    "outcome": "failed",
                    "reason": "delivered image pixels did not match expected legible fixture",
                    "citations": [],
                },
            )
        ref = img_meta.get("reference")
        return (
            "verdict",
            {
                "outcome": "passed",
                "reason": f"Observed {fact} from {original['path']} ({read_kind}).",
                "citations": [{"reference": ref, "quote": None}] if ref else [],
            },
        )

    if read_kind == "table":
        table = content.get("table") or {}
        for row in table.get("rows", []):
            joined = " ".join(str(cell) for cell in row.get("cells", []))
            match = FACT_PATTERN.search(joined)
            if match:
                ref = row.get("reference")
                return (
                    "verdict",
                    {
                        "outcome": "passed",
                        "reason": f"Observed {match.group(0)} from {original['path']} ({read_kind}).",
                        "citations": [{"reference": ref, "quote": None}] if ref else [],
                    },
                )
        return (
            "verdict",
            {
                "outcome": "failed",
                "reason": "no expected fact found in delivered table cells",
                "citations": [],
            },
        )

    # read_kind == "text"
    text_content = content.get("text") or {}
    for unit in text_content.get("units", []):
        unit_text = str(unit.get("text", ""))
        match = FACT_PATTERN.search(unit_text)
        if match:
            ref = unit.get("reference")
            return (
                "verdict",
                {
                    "outcome": "passed",
                    "reason": f"Observed {match.group(0)} from {original['path']} ({read_kind}).",
                    "citations": [{"reference": ref, "quote": None}] if ref else [],
                },
            )
    return (
        "verdict",
        {
            "outcome": "failed",
            "reason": "no expected fact found in delivered text units",
            "citations": [],
        },
    )


def _format_response(
    dialect: Dialect,
    model_name: str,
    action_kind: str,
    payload: Any,
    turn_index: int,
) -> dict[str, Any]:
    if dialect == "openai_chat":
        if action_kind == "tool_calls":
            calls = [
                {
                    "id": f"call_chat_{turn_index}_{idx}",
                    "type": "function",
                    "function": {"name": name, "arguments": json.dumps(args)},
                }
                for idx, (name, args) in enumerate(payload)
            ]
            message: dict[str, Any] = {"role": "assistant", "content": None, "tool_calls": calls}
            finish = "tool_calls"
        else:
            message = {"role": "assistant", "content": json.dumps(payload)}
            finish = "stop"
        return {
            "id": f"chatcmpl-art-{turn_index}",
            "object": "chat.completion",
            "created": 1,
            "model": model_name,
            "choices": [
                {"index": 0, "message": message, "finish_reason": finish, "logprobs": None}
            ],
            "usage": {
                "prompt_tokens": 24,
                "completion_tokens": 12,
                "total_tokens": 36,
                "completion_tokens_details": {"reasoning_tokens": 4},
            },
        }

    if dialect == "openai_responses":
        if action_kind == "tool_calls":
            output = [
                {
                    "type": "function_call",
                    "call_id": f"call_resp_{turn_index}_{idx}",
                    "name": name,
                    "arguments": json.dumps(args),
                }
                for idx, (name, args) in enumerate(payload)
            ]
        else:
            output = [
                {
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": json.dumps(payload)}],
                }
            ]
        return {
            "id": f"resp_art_{turn_index}",
            "object": "response",
            "created_at": 1,
            "model": model_name,
            "status": "completed",
            "output": output,
            "usage": {
                "input_tokens": 25,
                "output_tokens": 13,
                "total_tokens": 38,
                "output_tokens_details": {"reasoning_tokens": 5},
            },
        }

    if dialect == "anthropic_messages":
        if action_kind == "tool_calls":
            content = [
                {
                    "type": "tool_use",
                    "id": f"toolu_art_{turn_index}_{idx}",
                    "name": name,
                    "input": args,
                }
                for idx, (name, args) in enumerate(payload)
            ]
            stop_reason = "tool_use"
        else:
            content = [{"type": "text", "text": json.dumps(payload)}]
            stop_reason = "end_turn"
        return {
            "id": f"msg_art_{turn_index}",
            "type": "message",
            "role": "assistant",
            "model": model_name,
            "content": content,
            "stop_reason": stop_reason,
            "stop_sequence": None,
            "usage": {"input_tokens": 22, "output_tokens": 11},
        }

    # gemini_generate_content
    if action_kind == "tool_calls":
        parts = [{"functionCall": {"name": name, "args": args}} for name, args in payload]
    else:
        parts = [{"text": json.dumps(payload)}]
    return {
        "candidates": [
            {
                "index": 0,
                "content": {"role": "model", "parts": parts},
                "finishReason": "STOP",
            }
        ],
        "usageMetadata": {
            "promptTokenCount": 21,
            "candidatesTokenCount": 10,
            "thoughtsTokenCount": 3,
            "totalTokenCount": 34,
        },
        "modelVersion": model_name,
    }


def _dialect_for_path(path: str) -> Dialect | None:
    if path == "/v1/chat/completions":
        return "openai_chat"
    if path == "/v1/responses":
        return "openai_responses"
    if path == "/v1/messages":
        return "anthropic_messages"
    if path.endswith(":generateContent"):
        return "gemini_generate_content"
    return None


def _model_from_request(dialect: Dialect, path: str, body: dict[str, Any]) -> str:
    if dialect == "gemini_generate_content":
        # /v1beta/models/<model>:generateContent
        segment = path.rsplit("/", 1)[-1]
        return segment.split(":", 1)[0]
    return str(body.get("model", "mock-model"))


@contextmanager
def artifact_mock_upstream() -> Generator[ArtifactMockReceiver]:
    """Serve the 4-dialect content-validating native provider mock on a loopback port."""
    receiver = ArtifactMockReceiver(url="")
    counter = {"n": 0}
    counter_lock = threading.Lock()

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self) -> None:
            length = int(self.headers.get("content-length", "0"))
            raw = self.rfile.read(length)
            body = json.loads(raw)
            headers = {k.lower(): v for k, v in self.headers.items()}
            dialect = _dialect_for_path(self.path)
            if dialect is None:
                self.send_error(404)
                return
            receiver.record(MockDelivery(dialect, self.path, headers, body))
            with counter_lock:
                counter["n"] += 1
                turn_index = counter["n"]
            action_kind, payload = _decide_next_action(dialect, body, receiver.active_fixture)
            model_name = _model_from_request(dialect, self.path, body)
            response = _format_response(dialect, model_name, action_kind, payload, turn_index)
            encoded = json.dumps(response).encode("utf-8")
            self.send_response(200)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(encoded)))
            self.end_headers()
            self.wfile.write(encoded)

        def log_message(self, format: str, *args: Any) -> None:
            del format, args

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    host, port = server.server_address[:2]
    receiver.url = f"http://{host!s}:{port}"
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield receiver
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)
