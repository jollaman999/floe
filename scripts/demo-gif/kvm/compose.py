# Inside the container: puts the Windows VM's recording and the Ubuntu
# container's recording side by side in two monitor bezels, with a keyboard
# and mouse drawn under the Windows one, labels and a caption per step, and
# writes the GIF. The two recordings are lined up on the moment the cursor
# crosses from Windows to Ubuntu.
# usage: compose.py DIR GIF
#   DIR has win/ (PPM frames and times.txt), take.mkv and marks.txt (the Ubuntu
#   take, scene_kvm.py), plan.json (plan.py's marks, in ms) and win.json
#   ({"go": seconds into the Windows recording when the play started}).
# Environment: DEMO_LANG (en, ko, ja, zh-CN), GIF_FPS (default 20), GIF_COLORS.
import json, os, subprocess, sys
from PIL import Image, ImageDraw, ImageFont

d, gif = sys.argv[1], sys.argv[2]
LANG = os.environ.get("DEMO_LANG", "en")
FPS = int(os.environ.get("GIF_FPS", "25"))
COLORS = int(os.environ.get("GIF_COLORS", "128"))

OFFSET = 160                                      # px the Ubuntu screen sits below the Windows one (plan.OFF)
CW, CH = 1200, 656
SW, SH = 528, 330                                 # one screen
BEZEL = 16
MON = (SW + 2 * BEZEL, SH + 2 * BEZEL)
MON_Y = 56
LEFT_X, RIGHT_X = 20, 20 + MON[0] + 40
OFFY = round(OFFSET * SH / 800)                   # the same offset, in this picture
LATENCY = float(os.environ.get("KVM_LATENCY", "0.15"))  # seconds the Windows play really starts after the go was sent (agent poll, HTTP), measured on the crossing

TEXT = {
    "en": {
        "font": ("/usr/share/fonts/truetype/ubuntu/Ubuntu-R.ttf", 0), "ass": "Ubuntu Sans",
        "win": "Windows - server (mouse and keyboard here)", "ubu": "Ubuntu - client",
        "c": ["Set it up in one window",
              "Put each screen where it really is",
              "Screens set off from each other? The cursor lines up as on your desk",
              "Type and copy on the Windows computer, the server",
              "Move the cursor past the edge and it carries on onto the Ubuntu screen, 1000 Hz, no lag",
              "The keyboard follows it, and the copied text pastes there",
              "Copy an image on Windows...",
              "...and paste it as a picture on Ubuntu",
              "Select files in Explorer and copy them...",
              "...and paste them into a folder on Ubuntu",
              "Move it back and it returns",
              "Or just drag files across"],
    },
    "ko": {
        "font": ("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc", 1), "ass": "Noto Sans CJK KR",
        "win": "Windows - 서버 (마우스와 키보드가 여기에 있음)", "ubu": "Ubuntu - 클라이언트",
        "c": ["설정은 창 하나로",
              "화면을 실제 놓인 자리대로",
              "모니터가 서로 어긋나 있어도 커서는 책상 위 모습 그대로 이어집니다",
              "서버인 Windows 컴퓨터에서 입력하고 복사합니다",
              "커서를 그대로 옆으로 넘기면 Ubuntu 화면으로 이어집니다. 1000Hz, 지연 없이",
              "키보드도 따라오고, 복사한 글이 그대로 붙여넣어집니다",
              "Windows에서 이미지를 복사하고...",
              "...Ubuntu에 그림으로 붙여넣습니다",
              "탐색기에서 파일을 골라 복사하고...",
              "...Ubuntu의 폴더에 붙여넣습니다",
              "다시 옆으로 넘기면 Windows로 돌아옵니다",
              "파일을 그대로 끌어 옆 화면에 놓아도 됩니다"],
    },
    "ja": {
        "font": ("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc", 0), "ass": "Noto Sans CJK JP",
        "win": "Windows - サーバー (マウスとキーボードはこちら)", "ubu": "Ubuntu - クライアント",
        "c": ["設定はひとつのウィンドウで",
              "画面を実際の置き場所のままに",
              "画面がずれて置かれていても、カーソルは机の上と同じようにつながります",
              "サーバーの Windows で入力してコピーします",
              "カーソルをそのまま横へ動かすと Ubuntu の画面へ続きます。1000Hz、遅延なし",
              "キーボードもついてきて、コピーしたテキストがそのまま貼り付きます",
              "Windows で画像をコピーして...",
              "...Ubuntu に画像として貼り付けます",
              "エクスプローラーでファイルを選んでコピーして...",
              "...Ubuntu のフォルダーに貼り付けます",
              "元へ動かすとカーソルは Windows に戻ります",
              "ファイルをそのままドラッグして、隣の画面に置くこともできます"],
    },
    "zh-CN": {
        "font": ("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc", 2), "ass": "Noto Sans CJK SC",
        "win": "Windows - 服务器(鼠标和键盘在这里)", "ubu": "Ubuntu - 客户端",
        "c": ["设置只需一个窗口",
              "屏幕放在实际的位置",
              "屏幕错开摆放也没关系,光标就像在你的桌面上一样衔接",
              "在服务器 Windows 上输入并复制",
              "把光标直接移到旁边，就会进入 Ubuntu 屏幕。1000Hz，零延迟",
              "键盘也跟着过去,复制的文字直接粘贴",
              "在 Windows 上复制一张图片...",
              "...在 Ubuntu 上粘贴成图片",
              "在资源管理器中选中文件并复制...",
              "...粘贴到 Ubuntu 的文件夹中",
              "再移回来，光标就回到 Windows",
              "也可以直接把文件拖到旁边的屏幕上"],
    },
}[LANG]


def background(path):
    im = Image.new("RGB", (CW, CH), (244, 245, 247))
    g = ImageDraw.Draw(im)
    path_, idx = TEXT["font"]
    font = ImageFont.truetype(path_, 22, index=idx)
    for x, dy, label in ((LEFT_X, 0, TEXT["win"]), (RIGHT_X, OFFY, TEXT["ubu"])):
        w = g.textlength(label, font=font)
        g.text((x + MON[0] / 2 - w / 2, 14 + dy), label, fill=(40, 44, 52), font=font)
    for x, dy in ((LEFT_X, 0), (RIGHT_X, OFFY)):
        top = MON_Y + dy
        g.rounded_rectangle((x, top, x + MON[0], top + MON[1]), 18, fill=(38, 40, 46))
        g.rounded_rectangle((x + 6, top + 6, x + MON[0] - 6, top + MON[1] - 6), 14, outline=(70, 73, 82), width=1)
        cx = x + MON[0] // 2
        g.polygon([(cx - 26, top + MON[1]), (cx + 26, top + MON[1]), (cx + 40, top + MON[1] + 26),
                   (cx - 40, top + MON[1] + 26)], fill=(120, 124, 134))
        g.rounded_rectangle((cx - 80, top + MON[1] + 24, cx + 80, top + MON[1] + 34), 5, fill=(96, 100, 110))
    # the link between the computers, stepping down to the lower screen
    y0 = MON_Y + MON[1] + 30
    y1 = y0 + OFFY
    x0, x1 = LEFT_X + MON[0] // 2 + 80, RIGHT_X + MON[0] // 2 - 80
    xm = (x0 + x1) // 2
    blue = (0, 120, 212)
    for x in range(x0, xm, 14):
        g.line((x, y0, min(x + 7, xm), y0), fill=blue, width=3)
    for y in range(y0, y1, 14):
        g.line((xm, y, xm, min(y + 7, y1)), fill=blue, width=3)
    for x in range(xm, x1, 14):
        g.line((x, y1, min(x + 7, x1), y1), fill=blue, width=3)
    g.ellipse((x0 - 5, y0 - 5, x0 + 5, y0 + 5), fill=blue)
    g.ellipse((x1 - 5, y1 - 5, x1 + 5, y1 + 5), fill=blue)
    lf = ImageFont.truetype("/usr/share/fonts/truetype/ubuntu/Ubuntu-B.ttf", 18)
    t = "Floe"
    w = g.textlength(t, font=lf)
    ly = (y0 + y1) / 2
    g.rounded_rectangle((xm - w / 2 - 12, ly - 16, xm + w / 2 + 12, ly + 16), 14, fill=(244, 245, 247), outline=blue, width=2)
    g.text((xm - w / 2, ly - 12), t, fill=blue, font=lf)
    y = y0
    # keyboard and mouse under the Windows monitor
    ky = MON_Y + MON[1] + 64
    kx = LEFT_X + MON[0] // 2 - 190
    g.rounded_rectangle((kx, ky, kx + 270, ky + 70), 10, fill=(214, 217, 224), outline=(150, 154, 164), width=2)
    for r in range(4):
        for c in range(13 if r < 3 else 0):
            g.rounded_rectangle((kx + 10 + c * 19.5, ky + 8 + r * 14, kx + 10 + c * 19.5 + 15, ky + 8 + r * 14 + 10), 2,
                                fill=(246, 247, 249))
    g.rounded_rectangle((kx + 56, ky + 52, kx + 214, ky + 62), 2, fill=(246, 247, 249))
    mx = kx + 310
    g.rounded_rectangle((mx, ky - 4, mx + 46, ky + 74), 23, fill=(214, 217, 224), outline=(150, 154, 164), width=2)
    g.line((mx + 23, ky - 3, mx + 23, ky + 28), fill=(150, 154, 164), width=2)
    g.line((mx + 2, ky + 28, mx + 44, ky + 28), fill=(150, 154, 164), width=2)
    g.rounded_rectangle((mx + 19, ky + 8, mx + 27, ky + 22), 4, fill=(0, 120, 212))
    # cables up to the monitor's stand
    g.line((kx + 135, ky, kx + 135, MON_Y + MON[1] + 34), fill=(120, 124, 134), width=3)
    g.line((mx + 23, ky - 4, mx + 23, ky - 18), fill=(120, 124, 134), width=3)
    g.line((mx + 23, ky - 18, kx + 135, ky - 18), fill=(120, 124, 134), width=3)
    im.save(path)


def ts(t):
    cs = int(round(max(t, 0) * 100))
    return f"{cs // 360000}:{cs // 6000 % 60:02d}:{cs // 100 % 60:02d}.{cs % 100:02d}"


def main():
    win = json.load(open(os.path.join(d, "win.json")))
    pm = json.load(open(os.path.join(d, "plan.json")))
    lm = dict(l.split() for l in open(os.path.join(d, "marks.txt")))
    lm = {k: float(v) for k, v in lm.items()}
    go = win["go"] + LATENCY
    wc = go + pm["cross"] / 1000
    a = lm["enter"] - wc                         # Ubuntu time = Windows time + a
    ws = go + pm["start"] / 1000 - 0.6
    we = go + pm["end"] / 1000
    dur = we - ws
    if lm["leave"] + 2.5 < we + a:
        sys.exit("compose: the Ubuntu take ends before the Windows play does")
    # concat list for the Windows frames, each held until the next one
    times = [l.split() for l in open(os.path.join(d, "win", "times.txt"))]
    lst = os.path.join(d, "win.txt")
    with open(lst, "w") as f:
        for i, (idx, t) in enumerate(times):
            nxt = float(times[i + 1][1]) if i + 1 < len(times) else float(t) + 0.05
            f.write(f"file 'win/{int(idx):05d}.ppm'\nduration {nxt - float(t):.4f}\n")
    bg = os.path.join(d, "bg.png")
    background(bg)
    ass = os.path.join(d, "kvm.ass")
    m = {k: v / 1000 for k, v in pm.items()}
    cap = [(m["set_start"], m["set_mid"]), (m["set_mid"], m["set_end"]), (m["off_start"], m["off_end"]),
           (m["off_end"], m["copied"] + 0.3), (m["copied"] + 0.3, m["paste"] - 0.4), (m["paste"] - 0.4, m["leave"]),
           (m["leave"], m["img_paste"] - 0.5), (m["img_paste"] - 0.5, m["img_leave"] + 0.5),
           (m["img_leave"] + 0.5, m["files_paste"] - 0.6), (m["files_paste"] - 0.6, m["files_leave"]),
           (m["files_leave"], m["drag_press"]), (m["drag_press"], m["drag_leave"])]
    fs = 21 if LANG == "en" else 20
    with open(ass, "w") as f:
        f.write(f"[Script Info]\nScriptType: v4.00+\nPlayResX: {CW}\nPlayResY: {CH}\nWrapStyle: 0\n\n"
                "[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, "
                "BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, "
                "Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n"
                f"Style: Cap,{TEXT['ass']},{fs},&H00302C2C,&H00302C2C,&H18FFFFFF,&H00000000,0,0,0,0,100,100,0,0,3,"
                "7,0,2,20,20,18,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n")
        for (a0, b0), text in zip(cap, TEXT["c"]):
            f.write(f"Dialogue: 0,{ts(a0 + go - ws)},{ts(b0 + go - ws)},Cap,,0,0,0,,{text}\n")
    # each recording is cut and scaled on its own first, so that no filter has
    # to hold frames while it waits for another input
    wclip, uclip = os.path.join(d, "win.mkv"), os.path.join(d, "ubuntu.mkv")
    scale = f"fps={FPS},scale={SW}:{SH}:flags=lanczos"
    subprocess.run(["ffmpeg", "-loglevel", "error", "-y", "-f", "concat", "-safe", "0", "-i", lst, "-vf",
                    f"trim=start={ws:.3f}:duration={dur:.3f},setpts=PTS-STARTPTS,{scale}", "-c:v", "libx264", "-qp", "0",
                    "-preset", "ultrafast", wclip], check=True)
    subprocess.run(["ffmpeg", "-loglevel", "error", "-y", "-ss", f"{ws + a:.3f}", "-t", f"{dur:.3f}", "-i",
                    os.path.join(d, "take.mkv"), "-vf", f"setpts=PTS-STARTPTS,{scale}", "-c:v", "libx264", "-qp", "0",
                    "-preset", "ultrafast", uclip], check=True)
    graph = (
        f"[0:v][1:v]overlay={LEFT_X + BEZEL}:{MON_Y + BEZEL}[b1];[b1][2:v]overlay={RIGHT_X + BEZEL}:{MON_Y + BEZEL + OFFY},"
        f"ass={ass},split[x][y];[x]palettegen=max_colors={COLORS}:stats_mode=diff[p];[y][p]paletteuse=dither=none:diff_mode=rectangle"
    )
    # the background is a still: one frame, held by -loop with the clips' rate
    subprocess.run(["ffmpeg", "-loglevel", "error", "-y", "-loop", "1", "-framerate", str(FPS), "-t", f"{dur:.3f}", "-i", bg,
                    "-i", wclip, "-i", uclip, "-filter_complex", graph.replace("[0:v][1:v]", "[0:v][1:v]", 1).replace("[b1][2:v]", "[b1][2:v]"),
                    "-t", f"{dur:.3f}", gif], check=True)
    print(f"shift {a:.3f}s, {dur:.1f}s, {os.path.getsize(gif) // 1024} KB")


main()
