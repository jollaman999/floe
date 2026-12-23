# Inside the container: puts the Windows VM's recording, the Ubuntu
# container's recordings (its first monitor, and its second from the moment
# it is plugged in) and the macOS VM's recording in monitor bezels, with a
# keyboard and mouse drawn under the Windows one, labels and a caption per
# step, and writes the GIF. Each client recording is lined up on the moment
# the cursor first enters its screen. The film starts with three monitors:
# Windows at the left, Ubuntu and the Mac in a row right of it. When Ubuntu
# gets its second monitor, that one shows up between Ubuntu's first and the
# Mac; once the settings window splits Ubuntu's monitors, Ubuntu's first
# monitor and Windows trade places.
# usage: compose.py DIR GIF
#   DIR has win/ (take.mkv, or PPM frames and times.txt), u1/ (Ubuntu: take.mkv of its
#   first monitor, take2.mkv of its second, which starts at the mark "mon" of
#   take.mkv's clock, and marks.txt: enter, mon, end), u2/ (the Mac, 16:9:
#   take.mkv and marks.txt: enter, end), plan.json (plan.py's marks, in ms)
#   and win.json ({"go": seconds into the Windows recording when the play
#   started}).
#   DIR may also have arm.ps1 (guest.py arm: the play's events), which sets
#   the pace: see pace().
# Environment: DEMO_LANG (en, ko, ja, zh-CN), GIF_THEME (light: a white page,
# the default; dark: GitHub's dark page), GIF_FPS (default 25), GIF_COLORS,
# GIF_MOVE and GIF_WAIT (how much faster the cursor's moves and the waits
# play, default 1.8 and 3; 1 and 1 keep the recording's pace).
import bisect, json, os, re, subprocess, sys
from PIL import Image, ImageDraw, ImageFont

d, gif = sys.argv[1], sys.argv[2]
LANG = os.environ.get("DEMO_LANG", "en")
FPS = int(os.environ.get("GIF_FPS", "25"))
COLORS = int(os.environ.get("GIF_COLORS", "128"))

# Everything is drawn on a big canvas, K times the film's size: the film
# shows it whole once there are four monitors, and in the first stage, with
# three, a 1:1 part of it round them (a camera that pulls back as the fourth
# one comes), so that the monitors fill the film's width in both.
CW, CH = 1552, 564                                # the film
K = 4 / 3
BW, BH = round(CW * K), round(CH * K)             # the big canvas
SW, SH = 491, 276                                 # a 1920x1080 screen (all four are), on it
MH = SH
BEZEL = 7
MON = (SW + 2 * BEZEL, SH + 2 * BEZEL)
MAC_MON = (SW + 2 * BEZEL, MH + 2 * BEZEL)
GAP = 8
STEP = MON[0] + GAP                               # from one place to the next
MARGIN = (BW - 4 * MON[0] - 3 * GAP) // 2
SLOT = [MARGIN + i * STEP for i in range(4)]
LABEL = 36                                        # the monitors' labels, at most
LABEL_H = 66
LABEL_GAP = 22                                    # from a label's foot to its monitor
KB = 0.85                                         # the keyboard and mouse, against their first size
KB_Y = 72                                         # and how far under the monitors they are
CONTENT = LABEL_H + MON[1] + KB_Y + round(72 * KB)    # labels down to the mouse
CAP_BAND = 68                                     # the captions' rows at the film's foot
# with four monitors the content sits in the middle of the rows above the
# captions; with three, the camera's top edge is just above the labels
Y0 = round(((CH - CAP_BAND) * K - CONTENT) / 2)
MON_Y = Y0 + LABEL_H
BASE = MON_Y + MON[1]                             # where every monitor stands
CAM_X, CAM_Y = (BW - CW) // 2, Y0 - 4             # the camera's corner in the first stage, 1:1
# Where each monitor's bezel is, in three stages: three monitors in the
# middle of the canvas (A), four once Ubuntu has its second monitor (B),
# and Ubuntu's first one left of Windows once split (C).
HALF = STEP // 2
A = {"win": SLOT[0] + HALF, "u1": SLOT[1] + HALF, "mac": SLOT[2] + HALF}
B = {"win": SLOT[0], "u1": SLOT[1], "u2": SLOT[2], "mac": SLOT[3]}
C = {"win": SLOT[1], "u1": SLOT[0], "u2": SLOT[2], "mac": SLOT[3]}
MOVE = 0.8                                        # how long a move takes
SPLIT_DELAY = 0.3                                 # after split_on, when the move starts
# While a settings window is up, a larger view of it at the film's right end
# (clear of Windows in every stage), as tall as the rows above the captions:
# the part of the window on the Windows screen (plan.SET_AT, scrolled) from
# the layout's heading down to the field to add a screen, and the view's
# scale; it steps away while Ubuntu's second monitor shows up.
ZOOM_SRC = (288, 188, 704, 318)
ZOOM = min((CH - CAP_BAND - 12) / ZOOM_SRC[3], 1.45)    # (wider would cover Windows)
ZW, ZH = round(ZOOM_SRC[2] * ZOOM), round(ZOOM_SRC[3] * ZOOM)
ZOOM_Y = 4
ZOOM_X = CW - ZW - 6 - 3
ZOOM_AWAY = 1.6                                   # seconds the view is away for the new monitor
CAP_FS = 40                                       # the captions, at most (one line each)
FAST_MOVE = float(os.environ.get("GIF_MOVE", "1.8"))
FAST_WAIT = float(os.environ.get("GIF_WAIT", "3"))
READ = 2.0                                        # seconds at the recording's pace after a caption comes
RESULT = 0.8                                      # and after a click, key or window shown, for what it does
LATENCY = float(os.environ.get("KVM_LATENCY", "0.15"))  # seconds the Windows play really starts after the go was sent (agent poll, HTTP), measured on the crossing

TEXT = {
    "en": {
        "font": ("/usr/share/fonts/truetype/ubuntu/Ubuntu-R.ttf", 0), "ass": "Ubuntu Sans",
        "win": "Windows - server (keyboard, mouse)",
        "ubu": ["Ubuntu - client", "Ubuntu - client, monitor 1", "Ubuntu - client, monitor 2"], "mac": "macOS 26 - client",
        "c": ["Set it up in one window",
              "Add the Mac and put it next to Ubuntu",
              "Profiles: switch the layout and back",
              "Copy text on Windows, paste it on Ubuntu and on the Mac",
              "Type on both with the server's keyboard",
              "Copy an image, paste it on both",
              "Drag a file onto each",
              "Ubuntu gets a second monitor: the layout shows it",
              "The cursor runs across both monitors to the Mac and back",
              "Right-click Ubuntu and split it: the server goes between its monitors",
              "Paste on both sides of the server, and on the Mac",
              "Type on each",
              "Paste the image on each",
              "Drop a file on each"],
    },
    "ko": {
        "font": ("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc", 1), "ass": "Noto Sans CJK KR",
        "win": "Windows - 서버 (키보드, 마우스)",
        "ubu": ["Ubuntu - 클라이언트", "Ubuntu - 클라이언트, 모니터 1", "Ubuntu - 클라이언트, 모니터 2"], "mac": "macOS 26 - 클라이언트",
        "c": ["설정은 창 하나로",
              "Mac을 추가해 Ubuntu 옆에 놓습니다",
              "프로필: 배치를 바꿨다가 되돌립니다",
              "Windows에서 복사한 글을 Ubuntu와 Mac에 붙여넣습니다",
              "서버 키보드로 양쪽에 입력합니다",
              "이미지를 복사해 양쪽에 붙여넣습니다",
              "파일을 하나씩 끌어다 놓습니다",
              "Ubuntu에 모니터가 하나 더 생기면 배치 그림에 바로 나타납니다",
              "커서가 두 모니터를 지나 Mac까지 갔다가 돌아옵니다",
              "Ubuntu를 우클릭해 나누면 서버가 두 모니터 사이로 들어갑니다",
              "서버 양쪽과 Mac에 붙여넣습니다",
              "각각에 입력합니다",
              "각각에 이미지를 붙여넣습니다",
              "각각에 파일을 놓습니다"],
    },
    "ja": {
        "font": ("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc", 0), "ass": "Noto Sans CJK JP",
        "win": "Windows - サーバー (キーボード、マウス)",
        "ubu": ["Ubuntu - クライアント", "Ubuntu - クライアント、モニター 1", "Ubuntu - クライアント、モニター 2"], "mac": "macOS 26 - クライアント",
        "c": ["設定はひとつのウィンドウで",
              "Mac を追加して Ubuntu の隣に置きます",
              "プロファイル: 配置を切り替えて戻します",
              "Windows でコピーしたテキストを Ubuntu と Mac に貼り付けます",
              "サーバーのキーボードで両方に入力します",
              "画像をコピーして両方に貼り付けます",
              "ファイルをそれぞれにドラッグします",
              "Ubuntu に 2 台目のモニター: 配置図にすぐ現れます",
              "カーソルは 2 台のモニターを通って Mac まで行き、戻ってきます",
              "Ubuntu を右クリックして分割: サーバーが 2 台のモニターの間に入ります",
              "サーバーの両側と Mac に貼り付けます",
              "それぞれに入力します",
              "それぞれに画像を貼り付けます",
              "それぞれにファイルを置きます"],
    },
    "zh-CN": {
        "font": ("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc", 2), "ass": "Noto Sans CJK SC",
        "win": "Windows - 服务器(键盘和鼠标)",
        "ubu": ["Ubuntu - 客户端", "Ubuntu - 客户端，显示器 1", "Ubuntu - 客户端，显示器 2"], "mac": "macOS 26 - 客户端",
        "c": ["设置只需一个窗口",
              "添加 Mac，把它放到 Ubuntu 旁边",
              "方案：切换布局，再切回来",
              "在 Windows 上复制文字，粘贴到 Ubuntu 和 Mac 上",
              "用服务器的键盘在两边输入",
              "复制一张图片，两边都粘贴",
              "把文件分别拖到两边",
              "Ubuntu 接上第二台显示器：布局图里立刻就能看到",
              "光标穿过两台显示器到 Mac，再回来",
              "右键点击 Ubuntu 并拆分：服务器位于它的两台显示器之间",
              "在服务器两侧和 Mac 上粘贴",
              "分别输入",
              "分别粘贴图片",
              "分别放下一个文件"],
    },
}[LANG]
THEME = os.environ.get("GIF_THEME", "light")
if THEME not in ("light", "dark"):
    sys.exit("compose: GIF_THEME is light or dark")
# the colours of each theme: the page, the labels, a bezel (its face, the line
# inside it, and round it), a stand (post, foot), the keyboard and mouse
# (body, edge, keys), their cables, the link, and the captions' box and text
# (ASS: &HAABBGGRR)
COL = {
    "light": {"bg": (255, 255, 255), "label": (40, 44, 52), "bezel": (38, 40, 46), "inner": (70, 73, 82), "rim": None,
              "post": (120, 124, 134), "foot": (96, 100, 110), "kb": (214, 217, 224), "kb_edge": (150, 154, 164),
              "key": (246, 247, 249), "cable": (120, 124, 134), "link": (0, 120, 212),
              "cap_box": "&H30302420", "cap_text": "&H00FFFFFF"},
    "dark": {"bg": (13, 17, 23), "label": (230, 237, 243), "bezel": (33, 38, 45), "inner": (72, 79, 88), "rim": (110, 118, 129),
             "post": (110, 118, 129), "foot": (139, 148, 158), "kb": (110, 118, 129), "kb_edge": (201, 209, 217),
             "key": (230, 237, 243), "cable": (139, 148, 158), "link": (88, 166, 255),
             "cap_box": "&H003D3630", "cap_text": "&H00FCF6F0"},
}[THEME]
BG = COL["bg"]
BLUE = COL["link"]


def canvas(fill=None):
    return Image.new("RGBA", (BW, BH), fill or (0, 0, 0, 0))


def font(size):
    path_, idx = TEXT["font"]
    return ImageFont.truetype(path_, size, index=idx)


def fit(g, text, size, width):
    """The largest font up to size that puts text within width."""
    while size > 12 and g.textlength(text, font=font(size)) > width:
        size -= 1
    return font(size)


def monitor(g, x, label, size=MON):
    """A bezel at x with its stand, standing on BASE, and its label above."""
    top = BASE - size[1]
    f = fit(g, label, LABEL, size[0] - 8)
    w = g.textlength(label, font=f)
    g.text((x + size[0] / 2 - w / 2, top - LABEL_GAP - g.textbbox((0, 0), label, font=f)[3]), label, fill=COL["label"], font=f)
    g.rounded_rectangle((x, top, x + size[0], BASE), 15, fill=COL["bezel"], outline=COL["rim"], width=2)
    g.rounded_rectangle((x + 4, top + 4, x + size[0] - 4, BASE - 4), 11, outline=COL["inner"], width=1)
    cx = x + size[0] // 2
    g.polygon([(cx - 24, BASE), (cx + 24, BASE), (cx + 37, BASE + 22), (cx - 37, BASE + 22)], fill=COL["post"])
    g.rounded_rectangle((cx - 75, BASE + 20, cx + 75, BASE + 30), 5, fill=COL["foot"])


def desk(g, x):
    """The keyboard and mouse under the monitor at x, with their cables up to its stand."""
    k = KB
    cx = x + MON[0] // 2
    ky = BASE + KB_Y
    kx = cx - 170 * k
    g.rounded_rectangle((kx, ky, kx + 250 * k, ky + 64 * k), 9, fill=COL["kb"], outline=COL["kb_edge"], width=2)
    for r in range(3):
        for c in range(12):
            x0, y0 = kx + (10 + c * 19.5) * k, ky + (8 + r * 13) * k
            g.rounded_rectangle((x0, y0, x0 + 15 * k, y0 + 9 * k), 2, fill=COL["key"])
    g.rounded_rectangle((kx + 52 * k, ky + 48 * k, kx + 198 * k, ky + 57 * k), 2, fill=COL["key"])
    mx = kx + 280 * k
    g.rounded_rectangle((mx, ky - 4 * k, mx + 42 * k, ky + 68 * k), 18, fill=COL["kb"], outline=COL["kb_edge"], width=2)
    g.line((mx + 21 * k, ky - 3 * k, mx + 21 * k, ky + 26 * k), fill=COL["kb_edge"], width=2)
    g.line((mx + 2 * k, ky + 26 * k, mx + 40 * k, ky + 26 * k), fill=COL["kb_edge"], width=2)
    g.rounded_rectangle((mx + 17 * k, ky + 7 * k, mx + 25 * k, ky + 20 * k), 4, fill=BLUE)
    g.line((kx + 125 * k, ky, kx + 125 * k, BASE + 30), fill=COL["cable"], width=3)
    g.line((mx + 21 * k, ky - 4 * k, mx + 21 * k, ky - 14), fill=COL["cable"], width=3)
    g.line((mx + 21 * k, ky - 14, kx + 125 * k, ky - 14), fill=COL["cable"], width=3)


def link(where, path):
    """The Floe link for one stage: a line from the Windows monitor to each client monitor."""
    im = canvas()
    g = ImageDraw.Draw(im)
    y0 = BASE + 30
    y1 = y0 + 16
    win = where["win"] + MON[0] // 2 + 80
    xs = sorted([win] + [x + MON[0] // 2 for k, x in where.items() if k != "win"])
    for x in range(xs[0], xs[-1], 18):
        g.line((x, y1, min(x + 9, xs[-1]), y1), fill=BLUE, width=4)
    for x in xs:
        g.line((x, y0, x, y1), fill=BLUE, width=4)
        g.ellipse((x - 6, y0 - 6, x + 6, y0 + 6), fill=BLUE)
    # the label on the line next to the Windows monitor, on the side with more room
    i = xs.index(win)
    nb = xs[i + 1] if i + 1 < len(xs) else xs[i - 1]
    lf = ImageFont.truetype("/usr/share/fonts/truetype/ubuntu/Ubuntu-B.ttf", 28)
    t = "Floe"
    w = g.textlength(t, font=lf)
    xm = (win + nb) // 2
    g.rounded_rectangle((xm - w / 2 - 15, y1 - 21, xm + w / 2 + 15, y1 + 21), 18, fill=BG, outline=BLUE, width=3)
    g.text((xm - w / 2, y1 - 17), t, fill=BLUE, font=lf)
    im.save(path)


def layer(name, draw):
    im = canvas()
    draw(ImageDraw.Draw(im))
    im.save(os.path.join(d, name))


def pictures():
    """The still layers, on the big canvas. A moving monitor is drawn where
    it stands in the first stage (A) and moved from there; Ubuntu's first
    monitor twice, with the label it has before and after the second one
    comes; the second one where it stays (B)."""
    canvas(BG + (255,)).convert("RGB").save(os.path.join(d, "bg.png"))
    layer("winmon.png", lambda g: (monitor(g, A["win"], TEXT["win"]), desk(g, A["win"])))
    layer("u1mon0.png", lambda g: monitor(g, A["u1"], TEXT["ubu"][0]))
    layer("u1mon1.png", lambda g: monitor(g, A["u1"], TEXT["ubu"][1]))
    layer("u2mon.png", lambda g: monitor(g, B["u2"], TEXT["ubu"][2]))
    layer("macmon.png", lambda g: monitor(g, A["mac"], TEXT["mac"], MAC_MON))
    for n, where in enumerate((A, B, C)):
        link(where, os.path.join(d, f"link{n}.png"))


def cap_font(text):
    """The caption's size: CAP_FS, or less to keep it on one line."""
    g = ImageDraw.Draw(Image.new("RGB", (8, 8)))
    return fit(g, text, CAP_FS, CW - 80).size


def ts(t):
    cs = int(round(max(t, 0) * 100))
    return f"{cs // 360000}:{cs // 6000 % 60:02d}:{cs // 100 % 60:02d}.{cs % 100:02d}"


def ease(t0):
    """0 before t0, 1 from t0 + MOVE, eased in between (overlay evaluates it per frame)."""
    c = f"clip((t-{t0:.3f})/{MOVE},0,1)"
    return f"({c}*{c}*(3-2*{c}))"


def pace(pm, caps, still):
    """How fast each part of the film plays, from the play's events (arm.ps1):
    [(from, to, speed)] in seconds of the film, which starts 0.6 s before the
    play. At the recording's pace: a while after each caption comes, after
    each click, key or window the play shows (what it does shows then), and
    the moments in still (plan-ms pairs: a monitor coming, the settings
    window drawing anew); the cursor's moves FAST_MOVE times as fast, and
    the waits with nothing moving FAST_WAIT times."""
    arm = os.path.join(d, "arm.ps1")
    t0, t1 = pm["start"] - 600, pm["end"]
    film = lambda ms: (ms - t0) / 1000
    if not os.path.exists(arm) or (FAST_MOVE == 1 and FAST_WAIT == 1):
        return [(0.0, film(t1), 1.0)]
    ev = [tuple(map(int, l.split())) for l in open(arm) if re.match(r"^\d+ \d+ -?\d+ -?\d+$", l.strip())]
    keep = [(c, c + READ * 1000) for c in caps]
    keep += [(e[0], e[0] + RESULT * 1000) for e in ev if e[1] in (1, 2, 4, 5, 6, 7)]
    keep += still
    moves = sorted(e[0] for e in ev if e[1] == 0)
    step = 40                                     # a frame at 25 a second

    def speed(t):
        if any(a <= t < b for a, b in keep):
            return 1.0
        i = bisect.bisect_left(moves, t - 60)
        return FAST_MOVE if i < len(moves) and moves[i] <= t + 60 else FAST_WAIT
    runs = []
    for t in range(t0, t1, step):
        v = speed(t)
        if runs and runs[-1][2] == v:
            runs[-1][1] = t + step
        else:
            runs.append([t, t + step, v])
    # no pace for less than a quarter second: it goes with the part before
    out = []
    for r in runs:
        if out and (r[1] - r[0] < 250 or out[-1][2] == r[2]):
            out[-1][1] = r[1]
        else:
            out.append(r)
    out[-1][1] = t1
    return [(film(a), film(b), v) for a, b, v in out]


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
    # a client's time = Windows time + shift[n], on the first crossing onto it
    shift = [lm["enter"] - (go + pm[c] / 1000) for lm, c in zip(lms, ("cross", "cross2"))]
    for name, lm, a in zip(("Ubuntu", "the Mac"), lms, shift):
        if lm["end"] < we + a:
            sys.exit(f"compose: the take of {name} ends before the Windows play does")
        if ws + a < 0:
            sys.exit(f"compose: the take of {name} starts after the Windows play does")
    # the Windows recording: win/take.mkv (kvm/pipeenc.py, 25 a second from
    # its first frame), or the PPM frames, each held until the next one
    if os.path.exists(os.path.join(d, "win", "take.mkv")):
        win_in = ["-i", os.path.join(d, "win", "take.mkv")]
    else:
        times = [l.split() for l in open(os.path.join(d, "win", "times.txt"))]
        lst = os.path.join(d, "win.txt")
        with open(lst, "w") as f:
            for i, (idx, t) in enumerate(times):
                nxt = float(times[i + 1][1]) if i + 1 < len(times) else float(t) + 0.05
                f.write(f"file 'win/{int(idx):05d}.ppm'\nduration {nxt - float(t):.4f}\n")
        win_in = ["-f", "concat", "-safe", "0", "-i", lst]
    pictures()
    ass = os.path.join(d, "kvm.ass")
    m = {k: v / 1000 for k, v in pm.items()}
    cap = [(m["set_start"], m["set_mid"]), (m["set_mid"], m["set_prof"]), (m["set_prof"], m["set_end"]),
           (m["notepad"], m["typ"]), (m["typ"], m["img"]), (m["img"], m["drop"]), (m["drop"], m["one_end"]),
           (m["split_start"], m["mon_seen"]), (m["mon_seen"], m["trip_end"]), (m["trip_end"], m["split_end"]),
           (m["sp_txt"], m["sp_typ"]), (m["sp_typ"], m["sp_img"]), (m["sp_img"], m["sp_drop"]), (m["sp_drop"], m["end"])]
    fs = CAP_FS
    tm_ms = (lms[0]["mon"] - shift[0] - go) * 1000      # the second monitor comes, on the play's clock
    runs = pace(pm, [pm[c] for c in ("set_start", "set_mid", "set_prof", "notepad", "typ", "img", "drop", "split_start",
                                     "mon_seen", "trip_end", "sp_txt", "sp_typ", "sp_img", "sp_drop")],
                [(tm_ms - 200, tm_ms + 1500), (pm["mon_seen"] - 2500, pm["mon_seen"] + 1500),
                 (pm["split_on"], pm["split_on"] + 3000)])
    # the film's time T, played at those paces: what it becomes
    warp = "+".join(f"clip(T-{a:.3f},0,{b - a:.3f})/{v:g}" for a, b, v in runs)
    out_dur = sum((b - a) / v for a, b, v in runs)
    with open(ass, "w") as f:
        f.write(f"[Script Info]\nScriptType: v4.00+\nPlayResX: {CW}\nPlayResY: {CH}\nWrapStyle: 0\n\n"
                "[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, "
                "BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, "
                "Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n"
                f"Style: Cap,{TEXT['ass']},{fs},{COL['cap_text']},{COL['cap_text']},{COL['cap_box']},&H00000000,0,0,0,0,100,100,0,0,3,"
                "9,0,2,20,20,6,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n")
        for (a0, b0), text in zip(cap, TEXT["c"]):
            f.write(f"Dialogue: 0,{ts(a0 + go - ws)},{ts(b0 + go - ws)},Cap,,0,0,0,,{{\\fs{cap_font(text)}}}{text}\n")
    # times in the film
    film = lambda t: t + go - ws
    # Ubuntu's second monitor: its take starts at "mon" of the first one's clock
    tm = min(max(lms[0]["mon"] - shift[0] - ws, 0.0), dur)
    ta = film(m["split_on"]) + SPLIT_DELAY
    tb = ta + MOVE
    # each recording is cut and scaled on its own first, so that no filter has
    # to hold frames while it waits for another input; Ubuntu's second
    # monitor is black until it comes on
    wclip, zclip = os.path.join(d, "win.mkv"), os.path.join(d, "zoom.mkv")
    u1a, u1b, mclip = (os.path.join(d, f"{n}.mkv") for n in ("ubuntu1", "ubuntu2", "mac"))
    scale = f"fps={FPS},scale={SW}:{SH}:flags=lanczos"
    enc = ["-c:v", "libx264", "-qp", "0", "-preset", "ultrafast"]
    subprocess.run(["ffmpeg", "-loglevel", "error", "-y", *win_in, "-vf",
                    f"trim=start={ws:.3f}:duration={dur:.3f},setpts=PTS-STARTPTS,{scale}", *enc, wclip], check=True)
    zx, zy, zw, zh = ZOOM_SRC
    subprocess.run(["ffmpeg", "-loglevel", "error", "-y", *win_in, "-vf",
                    f"trim=start={ws:.3f}:duration={dur:.3f},setpts=PTS-STARTPTS,fps={FPS},crop={zw}:{zh}:{zx}:{zy},"
                    f"scale={ZW}:{ZH}:flags=lanczos,pad={ZW + 6}:{ZH + 6}:3:3:color=0x{BLUE[0]:02x}{BLUE[1]:02x}{BLUE[2]:02x}", *enc, zclip], check=True)
    subprocess.run(["ffmpeg", "-loglevel", "error", "-y", "-ss", f"{ws + shift[0]:.3f}", "-t", f"{dur:.3f}", "-i",
                    os.path.join(d, "u1", "take.mkv"), "-vf", f"setpts=PTS-STARTPTS,{scale}", *enc, u1a], check=True)
    subprocess.run(["ffmpeg", "-loglevel", "error", "-y", "-i", os.path.join(d, "u1", "take2.mkv"), "-vf",
                    f"setpts=PTS-STARTPTS,{scale},tpad=start_duration={tm:.3f}:color=black", "-t", f"{dur:.3f}",
                    *enc, u1b], check=True)
    subprocess.run(["ffmpeg", "-loglevel", "error", "-y", "-ss", f"{ws + shift[1]:.3f}", "-t", f"{dur:.3f}", "-i",
                    os.path.join(d, "u2", "take.mkv"), "-vf",
                    f"setpts=PTS-STARTPTS,fps={FPS},scale={SW}:{MH}:flags=lanczos", *enc, mclip], check=True)
    # how far each moving monitor is from where it stands first, at time t
    e1, e2 = ease(tm), ease(ta)
    dx = {k: f"({B[k] - A[k]}*{e1}+{C[k] - B[k]}*{e2})" for k in ("win", "u1", "mac")}
    y = BASE - MON[1] + BEZEL
    ym = BASE - MAC_MON[1] + BEZEL
    # the camera: 1:1 round the first stage's three monitors, pulling back to
    # the whole canvas as the fourth one comes (as the monitors move, eased)
    pull = ease(tm).replace("(t-", "(it-")
    camera = (f"zoompan=z='{K}-{K - 1}*{pull}':x='{CAM_X}*(1-{pull})':y='{CAM_Y}*(1-{pull})'"
              f":d=1:s={CW}x{CH}:fps={FPS}")
    # the settings window: laid out, shown for the second monitor (away while
    # it comes in, and gone with the window), shown again for the split
    zones = [(film(m["set_start"]) + 0.15, film(m["set_end"]) - 0.1),
             (film(m["split_start"]) + 0.15, tm - 0.05), (tm + ZOOM_AWAY, film(m["mon_seen"]) + 1.5),
             (film(m["trip_end"]) + 0.15, film(m["split_end"]) - 0.1)]
    graph = (
        # the link of each stage: out as the monitors move, in again in its new shape
        f"[5:v]format=rgba,fade=t=out:st={tm - 0.2:.3f}:d=0.3:alpha=1[l0];"
        f"[6:v]format=rgba,fade=t=in:st={tm + MOVE - 0.1:.3f}:d=0.3:alpha=1,fade=t=out:st={ta - 0.2:.3f}:d=0.3:alpha=1[l1];"
        f"[7:v]format=rgba,fade=t=in:st={tb - 0.1:.3f}:d=0.3:alpha=1[l2];"
        # Ubuntu's first monitor takes its number as the second comes in
        f"[8:v]format=rgba,fade=t=out:st={tm + 0.3:.3f}:d=0.2:alpha=1[ua];"
        f"[9:v]format=rgba,fade=t=in:st={tm + 0.3:.3f}:d=0.2:alpha=1[ub];"
        f"[12:v]format=rgba,fade=t=in:st={tm + 0.2:.3f}:d=0.6:alpha=1[u2m];"
        f"[0:v][l0]overlay=0:0[a0];[a0][l1]overlay=0:0[a1];[a1][l2]overlay=0:0[a2];"
        f"[a2][ua]overlay=x='{dx['u1']}':y=0[a3];[a3][ub]overlay=x='{dx['u1']}':y=0[a4];"
        f"[a4][10:v]overlay=x='{dx['win']}':y=0[a5];[a5][11:v]overlay=x='{dx['mac']}':y=0[a6];"
        f"[a6][u2m]overlay=0:0:enable='gte(t,{tm:.3f})'[a7];"
        f"[a7][1:v]overlay=x='{A['win'] + BEZEL}+{dx['win']}':y={y}[b1];"
        f"[b1][2:v]overlay=x='{A['u1'] + BEZEL}+{dx['u1']}':y={y}[b2];"
        f"[b2][3:v]overlay={B['u2'] + BEZEL}:{y}:enable='gte(t,{tm + 0.5:.3f})'[b3];"
        f"[b3][4:v]overlay=x='{A['mac'] + BEZEL}+{dx['mac']}':y={ym},{camera}[b4];"
        f"[13:v]split=4[z0][z1][z2][z3];"
        f"[b4][z0]overlay={ZOOM_X}:{ZOOM_Y}:enable='between(t,{zones[0][0]:.2f},{zones[0][1]:.2f})'[b5];"
        f"[b5][z1]overlay={ZOOM_X}:{ZOOM_Y}:enable='between(t,{zones[1][0]:.2f},{zones[1][1]:.2f})'[b6];"
        f"[b6][z2]overlay={ZOOM_X}:{ZOOM_Y}:enable='between(t,{zones[2][0]:.2f},{zones[2][1]:.2f})'[b7];"
        f"[b7][z3]overlay={ZOOM_X}:{ZOOM_Y}:enable='between(t,{zones[3][0]:.2f},{zones[3][1]:.2f})',"
        f"ass={ass},setpts='({warp})/TB',fps={FPS},split[x][y];[x]palettegen=max_colors={COLORS}:stats_mode=diff[p];[y][p]paletteuse=dither=none:diff_mode=rectangle"
    )
    # the stills: one frame each, held by -loop with the clips' rate
    still = lambda name: ["-loop", "1", "-framerate", str(FPS), "-t", f"{dur:.3f}", "-i", os.path.join(d, name)]
    subprocess.run(["ffmpeg", "-loglevel", "error", "-y", *still("bg.png"),
                    "-i", wclip, "-i", u1a, "-i", u1b, "-i", mclip,
                    *still("link0.png"), *still("link1.png"), *still("link2.png"),
                    *still("u1mon0.png"), *still("u1mon1.png"), *still("winmon.png"), *still("macmon.png"),
                    *still("u2mon.png"), "-i", zclip, "-filter_complex", graph, "-t", f"{out_dur:.3f}", gif], check=True)
    print(f"shift {shift[0]:.3f}s {shift[1]:.3f}s, second monitor at {tm:.1f}s, {dur:.1f}s played in {out_dur:.1f}s, "
          f"{os.path.getsize(gif) // 1024} KB")


main()
