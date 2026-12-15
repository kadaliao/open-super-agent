"""测试用的小文件：PDF、docx、xlsx、pptx，都在测试里现造（几 KB），不往仓库里放样本。

PDF 是手写的最小结构，文字用 CID 字体（不嵌入字形，取文字用不着）：
- "tounicode"：Identity-H + ToUnicode 表，Chrome、Word 导出的 PDF 大多是这样
- "ucs2"：内置的中文字体 STSong-Light，编码 UniGB-UCS2-H，没有 ToUnicode（reportlab 这类工具生成的）
- "broken"：ToUnicode 表对错了（字体没带编码、或者编码表坏了时取出来的样子）：每个字都对到生僻字和怪符号上
- "image"：页面上只有一张图（扫描件）
"""
import io
import zipfile


def _pdf(objs: list[bytes]) -> bytes:
    out = io.BytesIO()
    out.write(b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\n")
    offs = []
    for i, o in enumerate(objs, 1):
        offs.append(out.tell())
        out.write(f"{i} 0 obj\n".encode() + o + b"\nendobj\n")
    xref = out.tell()
    out.write(f"xref\n0 {len(objs) + 1}\n0000000000 65535 f \n".encode())
    for o in offs:
        out.write(f"{o:010d} 00000 n \n".encode())
    out.write(f"trailer\n<< /Size {len(objs) + 1} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n".encode())
    return out.getvalue()


def _stream(data: bytes, extra: str = "") -> bytes:
    return f"<< /Length {len(data)} {extra}>>\nstream\n".encode() + data + b"\nendstream"


def pdf(pages: list[str], mode: str = "tounicode") -> bytes:
    chars = sorted({c for p in pages for c in p})
    cid = {c: i + 1 for i, c in enumerate(chars)}
    n = len(pages)
    # 1 目录，2 页面树，3 字体，4 子字体，5 字体描述，6 ToUnicode，7 图片；之后每页两个对象（页面、内容）
    kids = " ".join(f"{8 + 2 * i} 0 R" for i in range(n))
    objs = [b"<< /Type /Catalog /Pages 2 0 R >>", f"<< /Type /Pages /Kids [{kids}] /Count {n} >>".encode()]
    if mode == "ucs2":
        objs.append(b"<< /Type /Font /Subtype /Type0 /BaseFont /STSong-Light /Encoding /UniGB-UCS2-H /DescendantFonts [4 0 R] >>")
        objs.append(b"<< /Type /Font /Subtype /CIDFontType0 /BaseFont /STSong-Light "
                    b"/CIDSystemInfo << /Registry (Adobe) /Ordering (GB1) /Supplement 2 >> /FontDescriptor 5 0 R /DW 1000 >>")
    else:
        tu = "" if mode == "none" else "/ToUnicode 6 0 R "
        objs.append(f"<< /Type /Font /Subtype /Type0 /BaseFont /ABCDEF+Song /Encoding /Identity-H /DescendantFonts [4 0 R] {tu}>>".encode())
        objs.append(b"<< /Type /Font /Subtype /CIDFontType2 /BaseFont /ABCDEF+Song "
                    b"/CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> /FontDescriptor 5 0 R /DW 1000 /CIDToGIDMap /Identity >>")
    objs.append(b"<< /Type /FontDescriptor /FontName /Song /Flags 4 /FontBBox [0 -120 1000 880] /ItalicAngle 0 "
                b"/Ascent 880 /Descent -120 /CapHeight 700 /StemV 80 >>")

    def target(c: str, i: int) -> int:
        if mode != "broken":
            return ord(c)
        return 0x9F80 + i if i % 2 else 0x00A2 + (i % 20)   # 生僻字和 ¢£¤¥ 这类符号轮着来

    pairs = [f"<{cid[c]:04X}> <{target(c, i):04X}>" for i, c in enumerate(chars)]
    blocks = "".join(f"{len(pairs[k:k + 100])} beginbfchar\n" + "\n".join(pairs[k:k + 100]) + "\nendbfchar\n"
                     for k in range(0, len(pairs), 100))
    cmap = ("/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n"
            "/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n/CMapName /Adobe-Identity-UCS def\n/CMapType 2 def\n"
            "1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n" + blocks +
            "endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend").encode()
    objs.append(_stream(cmap))
    objs.append(_stream(b"\x80\x80\x80", "/Type /XObject /Subtype /Image /Width 1 /Height 1 /ColorSpace /DeviceRGB /BitsPerComponent 8 "))
    for i, text in enumerate(pages):
        objs.append(f"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Resources << /Font << /F1 3 0 R >> "
                    f"/XObject << /Im1 7 0 R >> >> /Contents {9 + 2 * i} 0 R >>".encode())
        if mode == "image":
            body = b"q 400 0 0 500 90 200 cm /Im1 Do Q"
        else:
            lines = []
            for k, line in enumerate(text.split("\n")):
                if mode == "ucs2":
                    hexs = line.encode("utf-16-be").hex().upper()
                else:
                    hexs = "".join(f"{cid[c]:04X}" for c in line)
                lines.append(f"BT /F1 12 Tf 50 {780 - 18 * k} Td <{hexs}> Tj ET")
            body = "\n".join(lines).encode()
        objs.append(_stream(body))
    return _pdf(objs)


def _zip(files: dict[str, str]) -> bytes:
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w", zipfile.ZIP_DEFLATED) as z:
        for name, text in files.items():
            z.writestr(name, text)
    return buf.getvalue()


W = 'xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"'


def docx(paragraphs: list[str], table: list[list[str]] | None = None) -> bytes:
    ps = "".join(f"<w:p><w:r><w:t xml:space=\"preserve\">{p}</w:t></w:r></w:p>" for p in paragraphs)
    tbl = ""
    if table:
        rows = "".join("<w:tr>" + "".join(f"<w:tc><w:p><w:r><w:t>{c}</w:t></w:r></w:p></w:tc>" for c in r) + "</w:tr>" for r in table)
        tbl = f"<w:tbl>{rows}</w:tbl>"
    return _zip({"[Content_Types].xml": "<Types/>", "word/document.xml": f'<?xml version="1.0"?><w:document {W}><w:body>{ps}{tbl}</w:body></w:document>'})


S = 'xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"'


def xlsx(sheets: dict[str, list[list]]) -> bytes:
    files = {}
    names = list(sheets)
    files["xl/workbook.xml"] = f"<workbook {S}><sheets>" + "".join(
        f'<sheet name="{n}" sheetId="{i + 1}" r:id="rId{i + 1}"/>' for i, n in enumerate(names)) + "</sheets></workbook>"
    files["xl/_rels/workbook.xml.rels"] = "<Relationships>" + "".join(
        f'<Relationship Id="rId{i + 1}" Type="x/worksheet" Target="worksheets/sheet{i + 1}.xml"/>' for i in range(len(names))) + "</Relationships>"
    for i, n in enumerate(names):
        rows = []
        for r, row in enumerate(sheets[n], 1):
            cells = []
            for c, v in enumerate(row):
                ref = chr(65 + c) + str(r)
                if isinstance(v, (int, float)):
                    cells.append(f'<c r="{ref}"><v>{v}</v></c>')
                else:
                    cells.append(f'<c r="{ref}" t="inlineStr"><is><t>{v}</t></is></c>')
            rows.append(f'<row r="{r}">{"".join(cells)}</row>')
        files[f"xl/worksheets/sheet{i + 1}.xml"] = f"<worksheet {S}><sheetData>{''.join(rows)}</sheetData></worksheet>"
    return _zip(files)


P = 'xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"'


def pptx(slides: list[str]) -> bytes:
    files = {"ppt/presentation.xml": f"<p:presentation {P}><p:sldIdLst>" + "".join(
        f'<p:sldId id="{256 + i}" r:id="rId{i + 1}"/>' for i in range(len(slides))) + "</p:sldIdLst></p:presentation>",
             "ppt/_rels/presentation.xml.rels": "<Relationships>" + "".join(
                 f'<Relationship Id="rId{i + 1}" Type="x/slide" Target="slides/slide{i + 1}.xml"/>' for i in range(len(slides))) + "</Relationships>"}
    for i, s in enumerate(slides):
        files[f"ppt/slides/slide{i + 1}.xml"] = (f"<p:sld {P}><p:cSld><p:spTree><p:sp><p:txBody>"
                                                 + "".join(f"<a:p><a:r><a:t>{line}</a:t></a:r></a:p>" for line in s.split("\n"))
                                                 + "</p:txBody></p:sp></p:spTree></p:cSld></p:sld>")
    return _zip(files)


def bomb_docx() -> bytes:
    """正文解压出来 41 MB 以上（压缩后几十 KB）。"""
    body = f'<?xml version="1.0"?><w:document {W}><w:body><w:p><w:r><w:t>' + "a" * (41 << 20) + "</w:t></w:r></w:p></w:body></w:document>"
    return _zip({"word/document.xml": body})
