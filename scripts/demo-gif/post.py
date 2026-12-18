# Cuts the long waits out of take.mkv using marks.txt, puts one caption per
# scene at the bottom and writes the GIF, plus a few frames to check.
# usage: post.py OUTDIR GIF [FRAMESDIR]
import os, subprocess, sys

# A kept range closer than this to the one before is joined to it.
MERGE = 2.0
WIDTH = int(os.environ.get("GIF_WIDTH", "960"))
FPS = int(os.environ.get("GIF_FPS", "25"))
COLORS = int(os.environ.get("GIF_COLORS", "80"))
STATS = os.environ.get("GIF_STATS", "full")
DITHER = os.environ.get("GIF_DITHER", "none")
# The tray dot's colours (LIME, GRAY, RED in tray/src/icon.rs). The
# dot is a few pixels, too few to earn a place among the palette's colours,
# so without these lime came out beige. Boxes of them go into what the
# palette is made from, not into the GIF.
DOT_COLORS = ["8fd14f", "8c959f", "cf222e"]


def read_marks(path):
    marks, vals = {}, {}
    for line in open(path):
        name, t, *rest = line.split()
        marks[name] = float(t)
        vals[name] = rest
    return marks, vals


def cut(raw):
    """Joins ranges less than MERGE apart; returns the ranges and the seconds skipped before each raw range."""
    segments, gaps = [], []
    for a, b in raw:
        if segments and a - segments[-1][1] < MERGE:
            gaps.append(0)
            segments[-1] = (segments[-1][0], b)
        else:
            gaps.append(round(a - segments[-1][1]) if segments else 0)
            segments.append((a, b))
    return segments, gaps


def edited(t, segments):
    """Source time -> time in the cut video; a time cut out maps to the cut."""
    base = 0.0
    for a, b in segments:
        if t <= b:
            return base + max(t - a, 0.0)
        base += b - a
    return base


LANG = os.environ.get("DEMO_LANG", "en")
FONT, CAPTIONS = {
    "en": ("Ubuntu Sans", {
        "tray": "A Floe client runs here, in the top bar's tray",
        "enter": "The cursor comes in from the server's screen...",
        "speed": "Every move arrives at once: 1000 Hz, no lag, like a mouse plugged in here",
        "typing": "...and the server's keyboard goes with it",
        "paste": "Text copied on the server is pasted here",
        "image": "Images too: copied on the server, pasted as a picture",
        "files": "Files too: copied on the server, pasted into this folder",
        "setup": "Set it up in one window",
        "place": "Put each screen where it really is",
        "back": "Push the cursor back off the edge and it returns",
    }),
    "ko": ("Noto Sans CJK KR", {
        "tray": "Floe 클라이언트가 상단 바의 트레이에서 실행 중입니다",
        "enter": "서버 화면에서 커서가 넘어오고...",
        "speed": "모든 움직임이 바로 도착합니다. 1000Hz, 지연 없이, 여기에 꽂은 마우스처럼",
        "typing": "...서버의 키보드도 함께 따라옵니다",
        "paste": "서버에서 복사한 글을 여기에 붙여넣습니다",
        "image": "이미지도 서버에서 복사해 그림으로 붙여넣을 수 있습니다",
        "files": "파일도 서버에서 복사해 이 폴더에 붙여넣습니다",
        "setup": "설정은 창 하나로",
        "place": "화면을 실제 놓인 자리대로",
        "back": "커서를 가장자리 밖으로 밀면 다시 돌아갑니다",
    }),
    "ja": ("Noto Sans CJK JP", {
        "tray": "Floe クライアントがトップバーのトレイで動いています",
        "enter": "サーバーの画面からカーソルが入ってきて...",
        "speed": "すべての動きがすぐに届きます。1000Hz、遅延なし、ここにつないだマウスのように",
        "typing": "...サーバーのキーボードもついてきます",
        "paste": "サーバーでコピーしたテキストをここに貼り付けます",
        "image": "画像もサーバーでコピーして、そのまま貼り付けられます",
        "files": "ファイルもサーバーでコピーして、このフォルダーに貼り付けます",
        "setup": "設定はひとつのウィンドウで",
        "place": "画面は実際に置いた場所のとおりに",
        "back": "カーソルを端から押し戻すと元に戻ります",
    }),
    "zh-CN": ("Noto Sans CJK SC", {
        "tray": "Floe 客户端在顶栏的托盘中运行",
        "enter": "光标从服务器的屏幕移了进来...",
        "speed": "每一次移动都即刻送达:1000Hz,零延迟,就像直接接在这台电脑上的鼠标",
        "typing": "...服务器的键盘也随之而来",
        "paste": "在服务器上复制的文字,粘贴到这里",
        "image": "图片也一样:在服务器上复制,在这里粘贴成图片",
        "files": "文件也可以:在服务器上复制,粘贴到这个文件夹",
        "setup": "一个窗口完成设置",
        "place": "屏幕按实际摆放的位置排列",
        "back": "把光标推回边缘,它就回去了",
    }),
}[LANG]


def plan(m):
    raw = [  # source time ranges kept, in order: settings, the editor, Writer, Files
        (m["settings"] - 0.2, m["settings_end"] - 0.15),
        (m["editor"] + 0.3, m["pasted"] + 0.8),
        (m["writer"] - 0.2, m["image_pasted"] + 0.7),
        (m["files"] - 0.2, m["end"] - 0.4),
    ]
    segments, _ = cut(raw)
    captions = [  # (source start, source end, text)
        (raw[0][0], m["layout_left"] + 0.5, CAPTIONS["setup"]),
        (m["layout_left"] + 0.5, raw[0][1], CAPTIONS["place"]),
        (raw[1][0], m["enter"], CAPTIONS["tray"]),
        (m["enter"], m["enter"] + 1.6, CAPTIONS["enter"]),
        (m["enter"] + 1.6, m["typing"], CAPTIONS["speed"]),
        (m["typing"], m["offer"], CAPTIONS["typing"]),
        (m["offer"], raw[1][1], CAPTIONS["paste"]),
        (raw[2][0], raw[2][1], CAPTIONS["image"]),
        (raw[3][0], m["files_pasted"] + 1.0, CAPTIONS["files"]),
        (m["files_pasted"] + 1.0, raw[3][1], CAPTIONS["back"]),
    ]
    return segments, captions


def ts(t):
    cs = int(round(t * 100))
    return f"{cs // 360000}:{cs // 6000 % 60:02d}:{cs // 100 % 60:02d}.{cs % 100:02d}"


def size(video):
    r = subprocess.run(
        ["ffprobe", "-v", "error", "-select_streams", "v:0", "-show_entries", "stream=width,height",
         "-of", "csv=p=0", video],
        capture_output=True, text=True, check=True,
    )
    w, h = (int(v) for v in r.stdout.strip().split(","))
    return WIDTH, round(h * WIDTH / w / 2) * 2


def main(out, gif, frames):
    m, vals = read_marks(os.path.join(out, "marks.txt"))
    if "fail" in m:
        sys.exit("scene failed: " + " ".join(vals["fail"]))
    segments, captions = plan(m)
    take = os.path.join(out, "take.mkv")
    w, h = size(take)

    ass = os.path.join(out, "captions.ass")
    fs = round((19 if LANG == "en" else 17) * w / 800)
    with open(ass, "w") as f:
        f.write(
            f"[Script Info]\nScriptType: v4.00+\nPlayResX: {w}\nPlayResY: {h}\nWrapStyle: 0\n\n"
            "[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, "
            "BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, "
            "Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n"
            # dark text on a light box, so the caption reads in a light themed GIF
            f"Style: Cap,{FONT},{fs},&H00302C2C,&H00302C2C,&H18F2F2F2,&H00000000,0,0,0,0,100,100,0,0,3,"
            "7,0,2,20,20,14,1\n\n"
            "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n"
        )
        for a, b, text in captions:
            f.write(f"Dialogue: 0,{ts(edited(a, segments))},{ts(edited(b, segments))},Cap,,0,0,0,,{text}\n")

    parts = "".join(
        f"[0:v]trim=start={a:.2f}:end={b:.2f},setpts=PTS-STARTPTS[s{i}];" for i, (a, b) in enumerate(segments)
    )
    graph = (
        parts
        + "".join(f"[s{i}]" for i in range(len(segments)))
        + f"concat=n={len(segments)}:v=1[c];"
        + f"[c]fps={FPS},scale={w}:{h}:flags=lanczos,ass={ass},split[x][y];"
        + "[x]format=rgb24,"
        + ",".join(f"drawbox=x={20 + 60 * i}:y=20:w=40:h=40:color=0x{c}:t=fill" for i, c in enumerate(DOT_COLORS))
        + f",palettegen=max_colors={COLORS}:stats_mode={STATS}[p];"
        + f"[y][p]paletteuse=dither={DITHER}:diff_mode=rectangle"
    )
    subprocess.run(["ffmpeg", "-loglevel", "error", "-y", "-i", take, "-filter_complex", graph, gif], check=True)
    total = sum(b - a for a, b in segments)
    print(f"segments {[(round(a, 2), round(b, 2)) for a, b in segments]} total {total:.1f}s size {w}x{h}")
    for a, b, text in captions:
        print(f"{edited(a, segments):6.2f}-{edited(b, segments):6.2f}  {text}")

    os.makedirs(frames, exist_ok=True)
    length = edited(segments[-1][1], segments)
    for i, (a, b, _) in enumerate(captions, 1):
        ea, eb = edited(a, segments), edited(b, segments)
        for tag, t in (("mid", (ea + eb) / 2), ("end", eb - 0.3)):
            subprocess.run(
                ["ffmpeg", "-loglevel", "error", "-y", "-i", gif, "-ss", f"{min(max(t, 0), length - 0.6):.2f}",
                 "-frames:v", "1", os.path.join(frames, f"cap{i:02d}-{tag}.png")],
                check=True,
            )
    print(f"frames in {frames}, gif {gif} {os.path.getsize(gif) // 1024} KB")


if __name__ == "__main__":
    main(sys.argv[1], sys.argv[2], sys.argv[3] if len(sys.argv) > 3 else os.path.join(sys.argv[1], "frames"))
