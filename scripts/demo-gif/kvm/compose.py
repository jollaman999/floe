# Inside the container: puts the Windows VM's recording and the two Ubuntu
# containers' recordings (Ubuntu, Kubuntu) side by side in three monitor bezels, with a keyboard
# and mouse drawn under the Windows one, labels and a caption per step, and
# writes the GIF. Each Ubuntu recording is lined up on the moment the cursor
# first enters its screen.
# usage: compose.py DIR GIF
#   DIR has win/ (PPM frames and times.txt), u1/ and u2/ with take.mkv and
#   marks.txt (the Ubuntu takes, scene_kvm.py), plan.json (plan.py's marks, in
#   ms) and win.json ({"go": seconds into the Windows recording when the play
#   started}).
# Environment: DEMO_LANG (en, ko, ja, zh-CN), GIF_FPS (default 20), GIF_COLORS.
import json, os, subprocess, sys
from PIL import Image, ImageDraw, ImageFont

d, gif = sys.argv[1], sys.argv[2]
LANG = os.environ.get("DEMO_LANG", "en")
FPS = int(os.environ.get("GIF_FPS", "25"))
COLORS = int(os.environ.get("GIF_COLORS", "128"))

CW, CH = 1440, 560
SW, SH = 448, 280                                 # one screen
BEZEL = 10
MON = (SW + 2 * BEZEL, SH + 2 * BEZEL)
MON_Y = 48
GAP = 12
MON_X = [6 + i * (MON[0] + GAP) for i in range(3)]   # Windows, Ubuntu, Kubuntu
# While the settings window is up, a larger view of it over the idle Ubuntu
# monitors: the window's place on the Windows screen (plan.SET_AT; its top
# 546 rows, down to the layout's side row once scrolled) and the view's scale
# and place in the picture.
ZOOM_SRC = (288, 14, 704, 546)
ZOOM = 0.9
ZW, ZH = round(ZOOM_SRC[2] * ZOOM), round(ZOOM_SRC[3] * ZOOM)
ZOOM_AT = (MON_X[1] + (MON_X[2] + MON[0] - MON_X[1] - ZW) // 2, 10)
LATENCY = float(os.environ.get("KVM_LATENCY", "0.15"))  # seconds the Windows play really starts after the go was sent (agent poll, HTTP), measured on the crossing

TEXT = {
    "en": {
        "font": ("/usr/share/fonts/truetype/ubuntu/Ubuntu-R.ttf", 0), "ass": "Ubuntu Sans",
        "win": "Windows - server (mouse and keyboard here)", "ubu": ["Ubuntu - client", "Kubuntu - client"],
        "c": ["Set it up in one window",
              "Add a second client and drag it next to the first one",
              "Profiles: keep several screen layouts and switch between them",
              "Pick a profile and the screens move to its layout",
              "Back to the first profile: the screens in a row again",
              "The cursor carries on from Windows to Ubuntu (GNOME), and on to Kubuntu (KDE Plasma)",
              "Type and copy on the Windows computer, the server",
              "Move past the edge onto Ubuntu, 1000 Hz, no lag",
              "The keyboard follows it, and the copied text pastes there",
              "Copy an image on Windows...",
              "...and paste it on Kubuntu, past Ubuntu",
              "Drag files from Windows across Ubuntu and drop them on Kubuntu"],
    },
    "ko": {
        "font": ("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc", 1), "ass": "Noto Sans CJK KR",
        "win": "Windows - 서버 (마우스와 키보드가 여기에 있음)", "ubu": ["Ubuntu - 클라이언트", "Kubuntu - 클라이언트"],
        "c": ["설정은 창 하나로",
              "클라이언트를 하나 더 추가해 첫 번째 옆에 끌어다 붙입니다",
              "프로필: 화면 배치를 여러 개 저장해 두고 바꿔 씁니다",
              "프로필을 고르면 화면이 그 배치로 옮겨집니다",
              "첫 번째 프로필로 돌아가면 다시 한 줄로 이어집니다",
              "커서가 Windows에서 Ubuntu(GNOME)로, 다시 Kubuntu(KDE Plasma)로 이어집니다",
              "서버인 Windows 컴퓨터에서 입력하고 복사합니다",
              "가장자리를 넘어 Ubuntu로. 1000Hz, 지연 없이",
              "키보드도 따라오고, 복사한 글이 그대로 붙여넣어집니다",
              "Windows에서 이미지를 복사하고...",
              "...Ubuntu를 지나 Kubuntu에 붙여넣습니다",
              "파일을 Windows에서 끌어 Ubuntu를 지나 Kubuntu에 놓습니다"],
    },
    "ja": {
        "font": ("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc", 0), "ass": "Noto Sans CJK JP",
        "win": "Windows - サーバー (マウスとキーボードはこちら)", "ubu": ["Ubuntu - クライアント", "Kubuntu - クライアント"],
        "c": ["設定はひとつのウィンドウで",
              "クライアントをもうひとつ追加して、1 台目の隣へドラッグします",
              "プロファイル: 画面の配置をいくつも保存して切り替えられます",
              "プロファイルを選ぶと、画面がその配置に移ります",
              "最初のプロファイルに戻すと、また一列につながります",
              "カーソルは Windows から Ubuntu (GNOME) へ、さらに Kubuntu (KDE Plasma) へ続きます",
              "サーバーの Windows で入力してコピーします",
              "端を越えて Ubuntu へ。1000Hz、遅延なし",
              "キーボードもついてきて、コピーしたテキストがそのまま貼り付きます",
              "Windows で画像をコピーして...",
              "...Ubuntu を越えて Kubuntu に貼り付けます",
              "ファイルを Windows からドラッグし、Ubuntu を越えて Kubuntu に置きます"],
    },
    "zh-CN": {
        "font": ("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc", 2), "ass": "Noto Sans CJK SC",
        "win": "Windows - 服务器(鼠标和键盘在这里)", "ubu": ["Ubuntu - 客户端", "Kubuntu - 客户端"],
        "c": ["设置只需一个窗口",
              "再添加一个客户端，把它拖到第一个旁边",
              "方案：保存多个屏幕布局，随时切换",
              "选中一个方案，屏幕就换成它的布局",
              "切回第一个方案，屏幕又排成一行",
              "光标从 Windows 进入 Ubuntu（GNOME），再继续进入 Kubuntu（KDE Plasma）",
              "在服务器 Windows 上输入并复制",
              "越过边缘进入 Ubuntu。1000Hz，零延迟",
              "键盘也跟着过去,复制的文字直接粘贴",
              "在 Windows 上复制一张图片...",
              "...穿过 Ubuntu，粘贴到 Kubuntu 上",
              "把文件从 Windows 拖过 Ubuntu，放到 Kubuntu 上"],
    },
}[LANG]


def background(path):
    im = Image.new("RGB", (CW, CH), (244, 245, 247))
    g = ImageDraw.Draw(im)
    path_, idx = TEXT["font"]
    font = ImageFont.truetype(path_, 20, index=idx)
    for x, label in zip(MON_X, [TEXT["win"]] + TEXT["ubu"]):
        w = g.textlength(label, font=font)
        g.text((x + MON[0] / 2 - w / 2, 12), label, fill=(40, 44, 52), font=font)
    for x in MON_X:
        top = MON_Y
        g.rounded_rectangle((x, top, x + MON[0], top + MON[1]), 15, fill=(38, 40, 46))
        g.rounded_rectangle((x + 5, top + 5, x + MON[0] - 5, top + MON[1] - 5), 12, outline=(70, 73, 82), width=1)
        cx = x + MON[0] // 2
        g.polygon([(cx - 22, top + MON[1]), (cx + 22, top + MON[1]), (cx + 34, top + MON[1] + 22),
                   (cx - 34, top + MON[1] + 22)], fill=(120, 124, 134))
        g.rounded_rectangle((cx - 68, top + MON[1] + 20, cx + 68, top + MON[1] + 29), 4, fill=(96, 100, 110))
    # the link: both Ubuntu computers talk to the Windows one
    y0 = MON_Y + MON[1] + 29
    y1 = y0 + 12
    blue = (0, 120, 212)
    xs = [MON_X[0] + MON[0] // 2 + 60, MON_X[1] + MON[0] // 2, MON_X[2] + MON[0] // 2]
    for x in range(xs[0], xs[2], 14):
        g.line((x, y1, min(x + 7, xs[2]), y1), fill=blue, width=3)
    for x in xs:
        g.line((x, y0, x, y1), fill=blue, width=3)
        g.ellipse((x - 5, y0 - 5, x + 5, y0 + 5), fill=blue)
    lf = ImageFont.truetype("/usr/share/fonts/truetype/ubuntu/Ubuntu-B.ttf", 18)
    t = "Floe"
    w = g.textlength(t, font=lf)
    xm = (xs[0] + xs[1]) // 2
    g.rounded_rectangle((xm - w / 2 - 12, y1 - 16, xm + w / 2 + 12, y1 + 16), 14, fill=(244, 245, 247), outline=blue, width=2)
    g.text((xm - w / 2, y1 - 12), t, fill=blue, font=lf)
    # keyboard and mouse under the Windows monitor
    ky = MON_Y + MON[1] + 74
    kx = MON_X[0] + MON[0] // 2 - 200
    g.rounded_rectangle((kx, ky, kx + 270, ky + 70), 10, fill=(214, 217, 224), outline=(150, 154, 164), width=2)
    for r in range(4):
        for c in range(13 if r < 3 else 0):
            g.rounded_rectangle((kx + 10 + c * 19.5, ky + 8 + r * 14, kx + 10 + c * 19.5 + 15, ky + 8 + r * 14 + 10), 2,
                                fill=(246, 247, 249))
    g.rounded_rectangle((kx + 56, ky + 52, kx + 214, ky + 62), 2, fill=(246, 247, 249))
    mx = kx + 300
    g.rounded_rectangle((mx, ky - 4, mx + 46, ky + 74), 23, fill=(214, 217, 224), outline=(150, 154, 164), width=2)
    g.line((mx + 23, ky - 3, mx + 23, ky + 28), fill=(150, 154, 164), width=2)
    g.line((mx + 2, ky + 28, mx + 44, ky + 28), fill=(150, 154, 164), width=2)
    g.rounded_rectangle((mx + 19, ky + 8, mx + 27, ky + 22), 4, fill=(0, 120, 212))
    # cables up to the monitor's stand
    g.line((kx + 135, ky, kx + 135, MON_Y + MON[1] + 29), fill=(120, 124, 134), width=3)
    g.line((mx + 23, ky - 4, mx + 23, ky - 16), fill=(120, 124, 134), width=3)
    g.line((mx + 23, ky - 16, kx + 135, ky - 16), fill=(120, 124, 134), width=3)
    im.save(path)


def ts(t):
    cs = int(round(max(t, 0) * 100))
    return f"{cs // 360000}:{cs // 6000 % 60:02d}:{cs // 100 % 60:02d}.{cs % 100:02d}"


def main():
    win = json.load(open(os.path.join(d, "win.json")))
    pm = json.load(open(os.path.join(d, "plan.json")))
    lms = []
    for n in (1, 2):
        lm = dict(l.split() for l in open(os.path.join(d, f"u{n}", "marks.txt")))
        lms.append({k: float(v) for k, v in lm.items()})
    go = win["go"] + LATENCY
    ws = go + pm["start"] / 1000 - 0.6
    we = go + pm["end"] / 1000
    dur = we - ws
    # Ubuntu n's time = Windows time + shift[n], on the first crossing onto it
    shift = [lm["enter"] - (go + pm[c] / 1000) for lm, c in zip(lms, ("cross", "cross2"))]
    for n, (lm, a) in enumerate(zip(lms, shift), 1):
        if lm["end"] < we + a:
            sys.exit(f"compose: the take of Ubuntu {n} ends before the Windows play does")
        if ws + a < 0:
            sys.exit(f"compose: the take of Ubuntu {n} starts after the Windows play does")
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
    cap = [(m["set_start"], m["set_mid"]), (m["set_mid"], m["set_prof"]), (m["set_prof"], m["set_pick"]), (m["set_pick"], m["set_back"]),
           (m["set_back"], m["set_end"]),
           (m["chain_start"], m["chain_end"]),
           (m["chain_end"], m["copied"] + 0.3), (m["copied"] + 0.3, m["paste"] - 0.4), (m["paste"] - 0.4, m["leave"]),
           (m["leave"], m["img_paste"] - 0.5), (m["img_paste"] - 0.5, m["img_leave"] + 0.5),
           (m["drag_press"] - 1.5, m["end"])]
    fs = 26 if LANG == "en" else 25
    with open(ass, "w") as f:
        f.write(f"[Script Info]\nScriptType: v4.00+\nPlayResX: {CW}\nPlayResY: {CH}\nWrapStyle: 0\n\n"
                "[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, "
                "BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, "
                "Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n"
                f"Style: Cap,{TEXT['ass']},{fs},&H00FFFFFF,&H00FFFFFF,&H30302420,&H00000000,0,0,0,0,100,100,0,0,3,"
                "9,0,2,20,20,14,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n")
        for (a0, b0), text in zip(cap, TEXT["c"]):
            f.write(f"Dialogue: 0,{ts(a0 + go - ws)},{ts(b0 + go - ws)},Cap,,0,0,0,,{text}\n")
    # each recording is cut and scaled on its own first, so that no filter has
    # to hold frames while it waits for another input
    wclip, zclip = os.path.join(d, "win.mkv"), os.path.join(d, "zoom.mkv")
    uclips = [os.path.join(d, f"ubuntu{n}.mkv") for n in (1, 2)]
    scale = f"fps={FPS},scale={SW}:{SH}:flags=lanczos"
    subprocess.run(["ffmpeg", "-loglevel", "error", "-y", "-f", "concat", "-safe", "0", "-i", lst, "-vf",
                    f"trim=start={ws:.3f}:duration={dur:.3f},setpts=PTS-STARTPTS,{scale}", "-c:v", "libx264", "-qp", "0",
                    "-preset", "ultrafast", wclip], check=True)
    zx, zy, zw, zh = ZOOM_SRC
    subprocess.run(["ffmpeg", "-loglevel", "error", "-y", "-f", "concat", "-safe", "0", "-i", lst, "-vf",
                    f"trim=start={ws:.3f}:duration={dur:.3f},setpts=PTS-STARTPTS,fps={FPS},crop={zw}:{zh}:{zx}:{zy},"
                    f"scale={ZW}:{ZH}:flags=lanczos,pad={ZW + 6}:{ZH + 6}:3:3:color=0x0078d4", "-c:v", "libx264",
                    "-qp", "0", "-preset", "ultrafast", zclip], check=True)
    z0, z1 = m["set_start"] + go - ws + 0.15, m["set_end"] + go - ws - 0.1
    for n, (a, uclip) in enumerate(zip(shift, uclips), 1):
        subprocess.run(["ffmpeg", "-loglevel", "error", "-y", "-ss", f"{ws + a:.3f}", "-t", f"{dur:.3f}", "-i",
                        os.path.join(d, f"u{n}", "take.mkv"), "-vf", f"setpts=PTS-STARTPTS,{scale}", "-c:v", "libx264",
                        "-qp", "0", "-preset", "ultrafast", uclip], check=True)
    y = MON_Y + BEZEL
    graph = (
        f"[0:v][1:v]overlay={MON_X[0] + BEZEL}:{y}[b1];[b1][2:v]overlay={MON_X[1] + BEZEL}:{y}[b2];"
        f"[b2][3:v]overlay={MON_X[2] + BEZEL}:{y}[b3];"
        f"[b3][4:v]overlay={ZOOM_AT[0] - 3}:{ZOOM_AT[1] - 3}:enable='between(t,{z0:.2f},{z1:.2f})',"
        f"ass={ass},split[x][y];[x]palettegen=max_colors={COLORS}:stats_mode=diff[p];[y][p]paletteuse=dither=none:diff_mode=rectangle"
    )
    # the background is a still: one frame, held by -loop with the clips' rate
    subprocess.run(["ffmpeg", "-loglevel", "error", "-y", "-loop", "1", "-framerate", str(FPS), "-t", f"{dur:.3f}", "-i", bg,
                    "-i", wclip, "-i", uclips[0], "-i", uclips[1], "-i", zclip, "-filter_complex", graph,
                    "-t", f"{dur:.3f}", gif], check=True)
    print(f"shift {shift[0]:.3f}s {shift[1]:.3f}s, {dur:.1f}s, {os.path.getsize(gif) // 1024} KB")


main()
