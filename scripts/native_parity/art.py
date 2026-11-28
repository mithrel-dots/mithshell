"""Original, offline artwork and pixel checks for the native parity gates."""
import numpy as np
from PIL import Image, ImageDraw


def sleeve():
    # The Night Transit sleeve from the private media render fixture.
    image = Image.new("RGB", (768, 768))
    draw = ImageDraw.Draw(image)
    for y in range(768):
        color = tuple(round(a + (b - a) * y / 767) for a, b in zip((255, 192, 116), (229, 88, 91)))
        draw.line((0, y, 767, y), fill=color)

    def disc(radius):
        return (384 - radius, 384 - radius, 384 + radius, 384 + radius)

    draw.ellipse(disc(337), fill="#edbd80")
    draw.ellipse(disc(330), fill="#101d32")
    for start, end, color in [(210, 256, "#29435a"), (222, 236, "#3f5a6b"),
                              (42, 76, "#244454"), (51, 59, "#345568")]:
        draw.pieslice(disc(324), start, end, fill=color)
    for r in range(147, 327, 9):
        draw.ellipse(disc(r), outline="#354557", width=2)
        draw.arc(disc(r), 205, 257, fill="#688893", width=2)
        draw.arc(disc(r), 40, 77, fill="#547981", width=2)
    draw.ellipse(disc(143), fill="#11273b")
    draw.ellipse(disc(128), fill="#ffe0a1")
    draw.ellipse(disc(121), fill="#f68869")
    label = Image.new("RGB", (243, 243), "#ec7766")
    d = ImageDraw.Draw(label)
    d.ellipse((94, 30, 188, 124), fill="#ffe1a2")
    d.polygon([(0, 155), (49, 107), (77, 126), (132, 83), (181, 136), (206, 110),
               (243, 143), (243, 243), (0, 243)], fill="#536a86")
    d.polygon([(0, 152), (39, 132), (88, 169), (146, 134), (190, 149), (226, 130),
               (243, 140), (243, 243), (0, 243)], fill="#155969")
    d.polygon([(0, 197), (42, 178), (92, 190), (153, 167), (205, 178), (243, 156),
               (243, 243), (0, 243)], fill="#21384c")
    mask = Image.new("L", label.size)
    ImageDraw.Draw(mask).ellipse((0, 0, 242, 242), fill=255)
    image.paste(label, (263, 263), mask)
    draw.ellipse(disc(11), fill="#ead4a4")
    draw.ellipse(disc(7), fill="#142239")
    return image.resize((512, 512), Image.Resampling.LANCZOS)


def poster(alternate):
    bg, ink, sun = (("#14c69a", "#23457e", "#ff853e") if alternate
                    else ("#df277e", "#352e70", "#ffe768"))
    image = Image.new("RGB", (230, 320), bg)
    draw = ImageDraw.Draw(image)
    draw.ellipse((38, 35, 172, 169), fill=sun)
    draw.polygon([(8, 221), (79, 112), (125, 166), (186, 92), (221, 199), (221, 274), (8, 274)], fill=ink)
    for i in range(3):
        draw.rectangle((20 + i * 16, 289, 28 + i * 16, 303), fill=sun)
    return image


def bounds(mask):
    ys, xs = np.where(mask)
    return (int(xs.min()), int(ys.min()), int(xs.max() + 1), int(ys.max() + 1)) if xs.size else None


def near(frame, rgb, tolerance):
    return np.max(np.abs(frame - np.asarray(rgb, dtype=np.int16)), axis=2) <= tolerance


def poster_box(frame, source):
    # Locate the fixture ink in the rendered preview; compare the entire poster,
    # including corners. A highlighted row, themed icon, or a crop cannot pass.
    box = bounds(near(frame, source.getpixel((0, 0)), 10))
    if box:
        x, y, r, b = box
        w, h = r - x, b - y
        if w >= 100 and h >= 140 and abs(w / h - source.width / source.height) < .035:
            reference = np.asarray(source.resize((w, h), Image.Resampling.LANCZOS))
            if np.abs(frame[y:b, x:r] - reference).mean() < 8:
                return box
    return None


def painted_boxes(frame):
    mask = ~near(frame, frame[0, 0], 8)
    xs = np.flatnonzero(mask.any(axis=0))
    boxes = []
    for span in np.split(xs, np.flatnonzero(np.diff(xs) > 1) + 1):
        if len(span) >= 8:
            x, r = int(span[0]), int(span[-1]) + 1
            ys = np.flatnonzero(mask[:, x:r].any(axis=1))
            boxes.append((x, int(ys[0]), r, int(ys[-1]) + 1))
    return boxes


def circular_art(frame, card, source):
    x, y, r, b = card
    patch = frame[y:b, x:r]
    red, green, blue = patch.transpose(2, 0, 1)
    orange = (red > 170) & (red - green > 27) & (red - blue > 54)
    extent = bounds(orange)
    if not extent:
        return None
    left, top, right, bottom = extent
    w, h = right - left, bottom - top
    size = round((w + h) / 2)
    if size < 18 or abs(w - h) > 7:
        return None
    best = None
    best_error = 12
    for d in range(size - 4, size + 6):
        j, i = np.ogrid[:d, :d]
        radius_squared = ((i + .5) / d - .5) ** 2 + ((j + .5) / d - .5) ** 2
        inside = radius_squared < .44 ** 2
        outside = radius_squared > .52 ** 2
        ref = np.asarray(source.resize((d, d), Image.Resampling.LANCZOS))
        ref_inside = ref[inside]
        for gy in range(max(0, top - 3), min(b - y - d, top + 3) + 1):
            for gx in range(max(0, left - 3), min(r - x - d, left + 3) + 1):
                tile = patch[gy:gy + d, gx:gx + d]
                seen = tile[inside]
                error = np.abs(seen - ref_inside).mean()
                if error >= best_error:
                    continue
                # The sleeve is square. Outside the circle its illustrated
                # corners must be missing, even though the disc inside matches.
                if near(tile, ref, 30)[outside].mean() > .05:
                    continue
                if np.corrcoef(seen.ravel(), ref_inside.ravel())[0, 1] > .97:
                    best_error = error
                    best = (x + gx, y + gy, d)
    return best
