"""Generate synthetic fixtures for read-only preview tests, without external packages."""
from pathlib import Path
import zlib, struct

root = Path(__file__).parent / "fixtures"
root.mkdir(exist_ok=True)
def chunk(key, data):
    return struct.pack(">I", len(data)) + key + data + struct.pack(">I", zlib.crc32(key+data))

width, height = 320, 180
colors = [(22, 49, 78), (21, 103, 148), (41, 173, 155), (244, 174, 93)]
pixels = b"".join(b"\x00" + b"".join(bytes(colors[min(3, (x+int(y*.35))//98)]) for x in range(width)) for y in range(height))
png = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)) + chunk(b"IDAT", zlib.compress(pixels)) + chunk(b"IEND", b"")
(root / "harbor.png").write_bytes(png)
stream = b"0.10 0.20 0.32 rg 0 0 320 180 re f\n0.15 0.65 0.56 rg 18 18 284 58 re f\nBT /F1 24 Tf 1 1 1 rg 20 115 Td (Sky Harbor) Tj ET\n"
objects = [
    b"<< /Type /Catalog /Pages 2 0 R >>",
    b"<< /Type /Pages /Count 1 /Kids [3 0 R] >>",
    b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 320 180] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>",
    b"<< /Length %d >>\nstream\n" % len(stream) + stream + b"endstream",
    b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
]
pdf = bytearray(b"%PDF-1.4\n")
offsets = []
for n, obj in enumerate(objects, 1):
    offsets.append(len(pdf))
    pdf.extend(b"%d 0 obj\n" % n + obj + b"\nendobj\n")
offset = len(pdf)
pdf.extend(b"xref\n0 6\n0000000000 65535 f \n")
for n in offsets:
    pdf.extend(b"%010d 00000 n \n"%n)
pdf.extend(b"trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n%d\n%%%%EOF\n"%offset)
(root / "harbor.pdf").write_bytes(pdf)
