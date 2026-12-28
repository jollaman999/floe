# On the Mac (macOS 26, /usr/bin/python3): the Mac side of the hero scene,
# the client right of Ubuntu's second monitor. Run over ssh by record_kvm.sh.
#   scene.py prep LANG SERVER        the Mac in the take's language, TextEdit
#                                    and a Finder window side by side, and the
#                                    client (FloeGif.app, mac/bundle.sh) started
#                                    against SERVER (HOST:PORT), the pairing
#                                    secret on stdin; prints "connected" once
#                                    it is
#   scene.py restore                 the client stopped, the windows closed and
#                                    the Mac's language as it was before prep
# Everything of its own is under ~/floe-gif; the language as it was is kept
# in ~/floe-gif/lang-before until restore, and the apps it hid and the Finder
# windows it closed (to clear the desktop) in ~/floe-gif/cleared.
import os, subprocess, sys, time

HOME = os.path.expanduser("~")
BASE = os.path.join(HOME, "floe-gif")
APP = os.path.join(BASE, "FloeGif.app")
CFG = os.path.join(BASE, "cfg")
RUN = os.path.join(BASE, "run")
LOG = os.path.join(BASE, "client.err")
BEFORE = os.path.join(BASE, "lang-before")
CLEARED = os.path.join(BASE, "cleared")
CURSOR = os.path.join(BASE, "cursor-before")   # the pointer size as it was
DROP = os.path.join(HOME, "Documents", "Floe")    # where the files dragged from Windows go
# the document the image is pasted into: rich text with attachments (TextEdit
# takes a picture into it without asking), in a folder of each take's own, as
# TextEdit saves what it has open into the file by itself
DOCS = os.path.join(BASE, "docs")
# window bounds, in the Mac's pixels: left, top, right, bottom (plan.py aims at them)
TEXTEDIT_AT = (100, 40, 940, 520)                 # where Ubuntu has its text editor (kvm/scene_kvm.py)
FINDER_AT = (1000, 540, 1860, 940)                 # and Files
LANGS = {"en": ("en-US", "en_US"), "ko": ("ko-KR", "ko_KR"), "ja": ("ja-JP", "ja_JP"),
         "zh-CN": ("zh-Hans-CN", "zh_CN")}


def run(*cmd, check=True):
    return subprocess.run(cmd, capture_output=True, text=True, check=check).stdout.strip()


def osa(script, check=True):
    return run("osascript", "-e", script, check=check)


def relaunch_ui():
    # the Finder, the Dock and the menu bar take the new language when they start
    for name in ("Finder", "Dock", "SystemUIServer", "ControlCenter"):
        run("killall", name, check=False)
    time.sleep(4)


def set_lang(langs, locale):
    run("defaults", "write", "-g", "AppleLanguages", "-array", *langs)
    run("defaults", "write", "-g", "AppleLocale", locale)


def stop_client():
    run("pkill", "-f", APP + "/Contents/MacOS/floe", check=False)


def close_windows():
    # left open from allowing the app in (mac/README.md): the settings, and the question itself
    osa('if application "System Settings" is running then tell application "System Settings" to quit', check=False)
    run("pkill", "-x", "universalAccessAuthWarn", check=False)
    osa('if application "TextEdit" is running then tell application "TextEdit" to quit saving no', check=False)
    time.sleep(1)
    # a sheet (one asking about the file format) keeps it from quitting: when all
    # it has open is this scene's, it is ended
    docs = osa('if application "TextEdit" is running then tell application "TextEdit" to get name of every document',
               check=False)
    if docs and all(d.strip().startswith("Floe.rtf") for d in docs.split(",")):
        run("pkill", "-x", "TextEdit", check=False)
    osa('tell application "Finder"\nrepeat with i from (count of windows) to 1 by -1\n'
        'if name of window i is "Floe" then close window i\nend repeat\nend tell', check=False)


def clear_desktop():
    """Hides the other apps' windows and closes the Finder's, noted for restore."""
    if os.path.exists(CLEARED):
        return
    apps = osa('tell application "System Events" to get name of every process whose visible is true')
    apps = [a.strip() for a in apps.split(",") if a.strip() and a.strip() not in ("Finder", "TextEdit")]
    paths = osa('set out to ""\ntell application "Finder"\nrepeat with i from 1 to count of windows\n'
                'try\nset out to out & (POSIX path of (target of window i as alias)) & linefeed\nend try\n'
                'end repeat\nend tell\nreturn out')
    with open(CLEARED, "w") as f:
        f.write("\t".join(apps) + "\n" + paths + "\n")
    for a in apps:
        osa(f'tell application "System Events" to set visible of process "{a}" to false')
    osa('tell application "Finder" to close every window')


def unclear_desktop():
    if not os.path.exists(CLEARED):
        return
    lines = open(CLEARED).read().split("\n")
    for p in lines[1:]:
        if p.strip():
            run("open", p.strip(), check=False)
    for a in lines[0].split("\t"):
        if a:
            subprocess.run(["osascript", "-e", f'tell application "System Events" to set visible of process "{a}" to true'],
                           capture_output=True)
    os.remove(CLEARED)


def prep(lang, server):
    secret = sys.stdin.readline().strip()
    if not os.path.exists(BEFORE):
        langs = run("defaults", "read", "-g", "AppleLanguages")
        langs = [l.strip().strip('",') for l in langs.strip("()").split("\n") if l.strip().strip('",')]
        locale = run("defaults", "read", "-g", "AppleLocale", check=False) or "en_US"
        with open(BEFORE, "w") as f:
            f.write(" ".join(langs) + "\n" + locale + "\n")
    stop_client()
    close_windows()
    want, locale = LANGS[lang]
    set_lang([want, "en-US"] if want != "en-US" else ["en-US"], locale)
    relaunch_ui()
    # again: a TextEdit that came back while it was asked about keeps the language it started in
    close_windows()
    # a bigger pointer, to be seen in the small picture of this screen
    if not os.path.exists(CURSOR):
        old = run("defaults", "read", "com.apple.universalaccess", "mouseDriverCursorSize", check=False)
        open(CURSOR, "w").write(old + "\n")
    run("defaults", "write", "com.apple.universalaccess", "mouseDriverCursorSize", "-float", "2", check=False)
    # after the Finder starts again: it opens again the windows it had
    clear_desktop()
    osa('tell application "Finder" to close every window', check=False)
    # the folder the files go to, empty, and an empty rich text document
    os.makedirs(DROP, exist_ok=True)
    for n in os.listdir(DROP):
        os.remove(os.path.join(DROP, n))
    note = os.path.join(DOCS, str(int(time.time())), "Floe.rtfd")
    os.makedirs(note)
    with open(os.path.join(note, "TXT.rtf"), "w") as f:
        f.write("{\\rtf1\\ansi\\deff0{\\fonttbl{\\f0 Helvetica;}}\\f0\\fs88 \\par}")
    run("open", "-a", "TextEdit", note)
    time.sleep(4)
    # an empty window it may open next to it
    osa('tell application "TextEdit" to close (every window whose name does not start with "Floe") saving no', check=False)
    osa('tell application "TextEdit" to set bounds of window 1 to {%d, %d, %d, %d}' % TEXTEDIT_AT)
    run("open", DROP)
    time.sleep(3)
    osa('tell application "Finder" to set bounds of window 1 to {%d, %d, %d, %d}' % FINDER_AT)
    # the client: its settings, status and log of its own
    os.makedirs(os.path.join(CFG, "floe"), exist_ok=True)
    os.makedirs(RUN, mode=0o700, exist_ok=True)
    known = os.path.join(CFG, "floe", "known_servers")    # the server's key of an earlier take
    if os.path.exists(known):
        os.remove(known)
    conf = os.path.join(CFG, "floe", "floe.conf")
    fd = os.open(conf, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    os.write(fd, (f"role = client\nserver = {server}\nname = macos\nsecret = {secret}\n"
                  f"swap_control_command = on\nlanguage = {lang}\n").encode())
    os.close(fd)
    open(LOG, "w").close()
    # "run", as the app starts at login: the client with the app's event loop on
    # its main thread, which a file drag that waits for its files needs
    run("open", "-n", "-a", APP, "--env", f"XDG_CONFIG_HOME={CFG}", "--env", f"XDG_RUNTIME_DIR={RUN}",
        "--stdout", os.path.join(BASE, "client.out"), "--stderr", LOG, "--args", "run")
    end = time.time() + 60
    while time.time() < end:
        if "connected to" in open(LOG, errors="replace").read():
            # the pointer out of the way, as on the other clients
            print("connected", flush=True)
            return
        time.sleep(0.3)
    sys.exit("scene: the Mac client did not connect:\n" + open(LOG, errors="replace").read()[-2000:])


def restore():
    stop_client()
    close_windows()
    if os.path.exists(BEFORE):
        langs, locale = open(BEFORE).read().split("\n")[:2]
        set_lang(langs.split(), locale)
        os.remove(BEFORE)
        relaunch_ui()
        close_windows()                         # the Finder opens again the windows it had
    unclear_desktop()
    if os.path.exists(CURSOR):
        old = open(CURSOR).read().strip()
        if old:
            run("defaults", "write", "com.apple.universalaccess", "mouseDriverCursorSize", "-float", old, check=False)
        else:
            run("defaults", "delete", "com.apple.universalaccess", "mouseDriverCursorSize", check=False)
        os.remove(CURSOR)
    print("restored", run("defaults", "read", "-g", "AppleLanguages").replace("\n", " "), flush=True)


if __name__ == "__main__":
    if sys.argv[1] == "prep":
        prep(sys.argv[2], sys.argv[3])
    elif sys.argv[1] == "restore":
        restore()
    else:
        sys.exit("usage: scene.py prep LANG SERVER | scene.py restore")
