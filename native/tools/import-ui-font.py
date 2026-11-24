"""Rasterize the project's UI font into an alpha atlas for the native client."""

from pathlib import Path

from PIL import Image, ImageDraw, ImageFont


root = Path(__file__).resolve().parents[2]
font = ImageFont.truetype(str(root / "TextMesh Pro/Fonts/PathwayGothicOne-Regular.ttf"), 24)
# Keep this order aligned with glyph_index in presentation/text.rs.
characters = [chr(code) for code in range(32, 127)]
characters += [chr(code) for code in range(160, 256)]
characters += list("‘’“”–—…")
left = min(font.getbbox(character, anchor="ls")[0] for character in characters)
right = max(font.getbbox(character, anchor="ls")[2] for character in characters)
ascent, descent = font.getmetrics()
width, height = right - left, ascent + descent
data = bytearray([width, height, -left])
for character in characters:
    glyph = Image.new("L", (width, height))
    ImageDraw.Draw(glyph).text((-left, ascent), character, font=font, fill=255, anchor="ls")
    # The shipped ASCII atlas rounds advances to the nearest pixel.
    data.append(round(font.getlength(character)))
    data.extend(glyph.tobytes())
(root / "native/assets/ui-font.alpha").write_bytes(data)
