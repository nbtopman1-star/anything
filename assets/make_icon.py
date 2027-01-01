"""生成 Anything 应用图标：蓝色圆角方形底 + 白色放大镜 + 镜片内文件线条。

产物：
  assets/anything.ico       多尺寸图标（16/24/32/48/64/128/256），供 exe 资源嵌入
  assets/anything.png       256px PNG
  assets/anything_64.rgba   64px 原始 RGBA 像素（供 GUI 运行时窗口图标 include_bytes!）

用法：python assets/make_icon.py
"""

from pathlib import Path

from PIL import Image, ImageDraw

HERE = Path(__file__).resolve().parent
MASTER = 1024

# 配色
BG_TOP = (79, 141, 247)     # #4F8DF7
BG_BOTTOM = (29, 78, 216)   # #1D4ED8
WHITE = (255, 255, 255, 255)
LENS_FILL = (224, 242, 254, 255)  # #E0F2FE
LINE = (59, 130, 246, 255)        # #3B82F6


def draw_master() -> Image.Image:
    img = Image.new("RGBA", (MASTER, MASTER), (0, 0, 0, 0))
    draw = ImageDraw.Draw(img)

    # 圆角方形底（竖向渐变）
    margin, radius = 64, 200
    x0, y0, x1, y1 = margin, margin, MASTER - margin, MASTER - margin
    grad = Image.new("RGBA", (MASTER, MASTER), (0, 0, 0, 0))
    gdraw = ImageDraw.Draw(grad)
    for y in range(y0, y1):
        t = (y - y0) / (y1 - y0)
        c = tuple(round(a + (b - a) * t) for a, b in zip(BG_TOP, BG_BOTTOM))
        gdraw.line([(x0, y), (x1, y)], fill=c + (255,))
    mask = Image.new("L", (MASTER, MASTER), 0)
    ImageDraw.Draw(mask).rounded_rectangle([x0, y0, x1, y1], radius=radius, fill=255)
    img.paste(grad, (0, 0), mask)
    draw = ImageDraw.Draw(img)

    # 放大镜：镜片中心、半径、环宽
    cx, cy, r_outer, ring = 420, 420, 250, 72
    r_inner = r_outer - ring

    # 手柄（45° 向右下，圆头）
    hx0 = cx + r_outer * 0.7071
    hy0 = cy + r_outer * 0.7071
    hx1, hy1 = 828, 828
    hw = 112
    draw.line([(hx0, hy0), (hx1, hy1)], fill=WHITE, width=hw)
    for (px, py) in ((hx0, hy0), (hx1, hy1)):
        draw.ellipse([px - hw / 2, py - hw / 2, px + hw / 2, py + hw / 2], fill=WHITE)

    # 镜片：白色外环 + 浅蓝镜面
    draw.ellipse([cx - r_outer, cy - r_outer, cx + r_outer, cy + r_outer], fill=WHITE)
    draw.ellipse([cx - r_inner, cy - r_inner, cx + r_inner, cy + r_inner], fill=LENS_FILL)

    # 镜片内的文件页（白色纸张 + 蓝色文字线条），裁剪到镜面圆内
    doc = Image.new("RGBA", (MASTER, MASTER), (0, 0, 0, 0))
    ddraw = ImageDraw.Draw(doc)
    dx0, dy0, dx1, dy1 = cx - 92, cy - 118, cx + 92, cy + 150
    ddraw.rounded_rectangle([dx0, dy0, dx1, dy1], radius=24, fill=WHITE)
    line_w = 18
    for i, (ly, lx1) in enumerate(((cy - 58, dx1 - 34), (cy - 8, dx1 - 34), (cy + 42, dx1 - 70))):
        ddraw.line([(dx0 + 34, ly), (lx1, ly)], fill=LINE, width=line_w)
    clip = Image.new("L", (MASTER, MASTER), 0)
    ImageDraw.Draw(clip).ellipse([cx - r_inner, cy - r_inner, cx + r_inner, cy + r_inner], fill=255)
    doc.putalpha(Image.composite(doc.getchannel("A"), Image.new("L", (MASTER, MASTER), 0), clip))
    img.alpha_composite(doc)
    return img


def main() -> None:
    master = draw_master()

    sizes = [16, 24, 32, 48, 64, 128, 256]
    # 逐尺寸 LANCZOS 缩放后合成多帧 ICO（Pillow 的 ICO 保存会按 sizes 自动缩放）
    master.resize((256, 256), Image.Resampling.LANCZOS).save(HERE / "anything.png")
    rgba64 = master.resize((64, 64), Image.Resampling.LANCZOS)
    (HERE / "anything_64.rgba").write_bytes(rgba64.tobytes())
    master.save(HERE / "anything.ico", format="ICO", sizes=[(s, s) for s in sizes])
    print("wrote", HERE / "anything.ico", HERE / "anything.png", HERE / "anything_64.rgba")


if __name__ == "__main__":
    main()
