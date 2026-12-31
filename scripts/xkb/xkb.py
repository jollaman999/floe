"""Builds the libxkbcommon and libxkbcommon-x11 the Linux program carries for
a system without them (app/src/own_xkb.rs), and moves them to newer versions.

    python3 -I scripts/xkb/xkb.py build OUT ARCH...
        builds OUT/ARCH/libxkbcommon.so.0 and libxkbcommon-x11.so.0 for x86_64
        or aarch64, from the sources scripts/xkb/sources (or the file given as
        --sources=FILE) names, fetched into OUT/src and held to the SHA-256
        there. Nothing is fetched or built when they are there already. Ends
        with 3 when they cannot be made here (no network, a tool missing),
        and with 4 when an archive is not the one named.
    python3 -I scripts/xkb/xkb.py check OUT ARCH...
        checks that what `build` made runs on glibc 2.31, and loads and uses
        the one for this computer.
    python3 -I scripts/xkb/xkb.py update OUT CHECK...
        looks for newer versions of the sources and, when they are the
        published ones and the command CHECK, its {} the file naming them,
        ends well, writes them into scripts/xkb/sources, and their notices
        into THIRD-PARTY-LICENSES.

It needs python3, a C compiler and bison 3.6 or newer, and nothing of X11: the
libxcb the libraries call is the system's at run time, and here a stand-in to
link against. The part of libxcb for the XKEYBOARD extension (libxcb-xkb) goes
into libxkbcommon-x11 itself, so that is not needed on the system either.
"""

import ctypes
import hashlib
import http.client
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import urllib.error
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
SOURCES = os.path.join(HERE, "sources")
NOTICES = os.path.join(ROOT, "THIRD-PARTY-LICENSES")
LIBS = ("libxkbcommon.so.0", "libxkbcommon-x11.so.0")
CANNOT = 3
WRONG = 4
# The oldest glibc the released program runs on.
GLIBC = (2, 31)

XORG = "https://xorg.freedesktop.org/archive/individual"
XKBCOMMON = "https://github.com/xkbcommon/libxkbcommon"
URLS = {
    "libxkbcommon": XKBCOMMON + "/archive/refs/tags/xkbcommon-{}.tar.gz",
    "libxcb": XORG + "/lib/libxcb-{}.tar.xz",
    "xcb-proto": XORG + "/proto/xcb-proto-{}.tar.xz",
}
# Who signs the X.Org releases of libxcb and xcb-proto: the primary keys of
# Matt Turner and Alan Coopersmith.
XORG_KEYS = (
    "3BB639E56F861FA2E86505690FDD682D974CA72A",
    "4A193C06D35E7C670FA4EF0BA2FB9E081F2D130E",
)
KEYSERVER = "https://keyserver.ubuntu.com/pks/lookup?op=get&options=mr&search=0x"

# config.h of libxkbcommon for glibc 2.31 and newer. A name the sources use
# and meson.build sets has to be here, None for one that stays unset, so that
# a new version asking for another one is not built without it.
CONFIG = {
    "_GNU_SOURCE": "1",
    "EXIT_INVALID_USAGE": "2",
    "LIBXKBCOMMON_VERSION": '"{version}"',
    "LIBXKBCOMMON_TOOL_PATH": '"/usr/libexec/xkbcommon"',
    # Every distribution has these two, as folders or as links to them.
    "DFLT_XKB_CONFIG_ROOT": '"/usr/share/X11/xkb"',
    "DFLT_XKB_LEGACY_ROOT": '"/usr/share/X11/xkb"',
    "DFLT_XKB_CONFIG_EXTRA_PATH": '"/etc/xkb"',
    "DFLT_XKB_CONFIG_UNVERSIONED_EXTENSIONS_PATH": None,
    "DFLT_XKB_CONFIG_VERSIONED_EXTENSIONS_PATH": None,
    "XLOCALEDIR": '"/usr/share/X11/locale"',
    "DEFAULT_XKB_RULES": '"evdev"',
    "DEFAULT_XKB_MODEL": '"pc105"',
    "DEFAULT_XKB_LAYOUT": '"us"',
    "DEFAULT_XKB_VARIANT": "NULL",
    "DEFAULT_XKB_OPTIONS": "NULL",
    "HAVE_UNISTD_H": "1",
    "HAVE_DIRENT_H": "1",
    "HAVE_XKB_EXTENSIONS_DIRECTORIES": "1",
    "HAVE___BUILTIN_EXPECT": "1",
    "HAVE_EACCESS": "1",
    "HAVE_EUIDACCESS": "1",
    "HAVE_MMAP": "1",
    "HAVE_MKOSTEMP": "1",
    "HAVE_POSIX_FALLOCATE": "1",
    "HAVE_STRNDUP": "1",
    "HAVE_ASPRINTF": "1",
    "HAVE_VASPRINTF": None,
    "HAVE_OPEN_MEMSTREAM": "1",
    "HAVE_SECURE_GETENV": "1",
    "HAVE___SECURE_GETENV": None,
    "HAVE_REAL_PATH": "1",
    "HAVE_NEWLOCALE": "1",
    # limits.h has it.
    "PATH_MAX": None,
}

CFLAGS = [
    "-std=c11", "-O2", "-fPIC", "-fvisibility=hidden", "-fno-strict-aliasing",
    "-fstack-protector-strong", "-D_FORTIFY_SOURCE=2",
    "-ffunction-sections", "-fdata-sections", "-w",
]
LDFLAGS = [
    "-shared", "-s", "-Wl,--gc-sections", "-Wl,-z,defs", "-Wl,-z,relro",
    "-Wl,-z,now", "-Wl,-z,noexecstack", "-Wl,--build-id=none",
]


class Cannot(Exception):
    """The libraries cannot be made or updated here; nothing is wrong. `whole`
    is all a command that failed said."""

    def __init__(self, said, whole=None):
        super().__init__(said)
        self.whole = whole


class Wrong(Exception):
    """Something is not what it has to be."""


def read_sources(path):
    """{name: (version, sha256)} of a sources file."""
    sources = {}
    with open(path, encoding="utf-8") as f:
        for line in f:
            if line.strip() and not line.startswith("#"):
                name, version, sha = line.split()
                sources[name] = (version, sha)
    if set(sources) != set(URLS):
        raise Wrong(f"{path} does not name {', '.join(URLS)}")
    return sources


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def fetch(url):
    try:
        with urllib.request.urlopen(url, timeout=30) as r:
            return r.read()
    except (urllib.error.URLError, http.client.HTTPException, OSError) as e:
        raise Cannot(f"cannot fetch {url}: {getattr(e, 'reason', e)}") from e


def archive(name, version, sha, out):
    """The archive of a source in OUT/src, fetched when it is not there."""
    url = URLS[name].format(version)
    path = os.path.join(out, "src", f"{name}-{version}{url[url.rindex('.tar'):]}")
    if os.path.exists(path):
        with open(path, "rb") as f:
            data = f.read()
        where = path
    else:
        data, where = fetch(url), url
    if sha256(data) != sha:
        raise Wrong(f"{where} is not the {name} {version} checked before: "
                    f"its SHA-256 is {sha256(data)}, not {sha}")
    if where is url:
        write(path, data)
    return path


def write(path, data):
    """Writes a file whole or not at all."""
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path + ".new", "wb") as f:
        f.write(data)
    os.replace(path + ".new", path)


def unpack(path, into):
    """The one folder in the archive at `path`, unpacked into `into`."""
    os.makedirs(into)
    with tarfile.open(path) as tar:
        if hasattr(tarfile, "data_filter"):
            tar.extractall(into, filter="data")
        else:
            tar.extractall(into)
    (folder,) = os.listdir(into)
    return os.path.join(into, folder)


def read(*path):
    with open(os.path.join(*path), encoding="utf-8") as f:
        return f.read()


def run(command, **kwargs):
    """What a command prints; the first line about an error when it fails."""
    r = subprocess.run(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                       universal_newlines=True, check=False, **kwargs)
    if r.returncode != 0:
        said = (r.stderr.strip() or r.stdout.strip() or f"status {r.returncode}").splitlines()
        error = next((line for line in said if "error" in line.lower()), said[-1])
        raise Cannot(f"{os.path.basename(command[0])} failed: {error}", "\n".join(said) + "\n")
    return r.stdout


def tool(*names):
    for name in names:
        if shutil.which(name):
            return name
    raise Cannot(f"{names[0]} is not installed")


def compiler(arch):
    if arch == platform.machine():
        return tool("cc", "gcc", "clang")
    return tool(f"{arch}-linux-gnu-gcc")


def number(version):
    return tuple(int(n) for n in version.split("."))


def xkbcommon_sources(tree, library):
    """The C files meson.build lists for `library`."""
    listed = re.search(library + r"_sources = \[(.*?)\n *\]", read(tree, "meson.build"), re.S)
    files = re.findall(r"'(src/[^']+\.c)'", listed.group(1)) if listed else []
    if not files:
        raise Cannot(f"libxkbcommon's meson.build lists no sources of {library}")
    return files


def config_h(tree, version, files):
    """config.h, once every name in it the sources use is one of CONFIG."""
    text = "".join(read(tree, f) for f in files)
    for folder, _, names in os.walk(os.path.join(tree, "src")):
        text += "".join(read(folder, n) for n in names if n.endswith((".h", ".y")))
    used = set(re.findall(r"\w+", text))
    asked = set(re.findall(r"configh_data\.set(?:10|_quoted)?\(\s*'(\w+)'", read(tree, "meson.build")))
    windows = {n for n in asked if n.startswith(("_CRT_", "WIN32_"))}
    unknown = sorted((asked & used) - set(CONFIG) - windows)
    if unknown:
        raise Cannot(f"libxkbcommon {version} is configured with {', '.join(unknown)}, "
                     "which scripts/xkb/xkb.py does not know")
    return "".join(f"#define {name} {value.replace('{version}', version)}\n"
                   for name, value in CONFIG.items() if value is not None)


def build_one(cc, sources, trees, work, out):
    """Builds both libraries with the compiler `cc` into `out`."""
    xkb, xcb, proto = (trees[n] for n in ("libxkbcommon", "libxcb", "xcb-proto"))
    version = sources["libxkbcommon"][0]
    needs = re.search(r"xcb-proto >= ([\d.]+)", read(xcb, "configure.ac"))
    if needs and number(needs.group(1)) > number(sources["xcb-proto"][0]):
        raise Cannot(f"libxcb {sources['libxcb'][0]} needs xcb-proto {needs.group(1)}")

    core = xkbcommon_sources(xkb, "libxkbcommon")
    x11 = xkbcommon_sources(xkb, "libxkbcommon_x11")
    gen = os.path.join(work, "gen")
    os.makedirs(os.path.join(gen, "xcb"))
    write(os.path.join(gen, "config.h"), config_h(xkb, version, core + x11).encode())
    parser = os.path.join(gen, "parser.c")
    run([tool("bison"), f"--defines={gen}/parser.h", "-o", parser, "-p", "_xkbcommon_",
         os.path.join(xkb, "src/xkbcomp/parser.y")])
    # libxcb's own generator writes the files of each extension.
    for part in ("xproto", "xkb"):
        run([sys.executable, os.path.join(xcb, "src/c_client.py"), "-c", "libxcb", "-l", "X",
             "-s", "3", "-p", proto, os.path.join(proto, f"src/{part}.xml")],
            cwd=make_dir(work, "gen", "xcb"))
    # The headers of libxcb name each other plainly, libxkbcommon as xcb/.
    for name in ("xcb.h", "xcbext.h"):
        shutil.copy(os.path.join(xcb, "src", name), os.path.join(gen, "xcb", name))
    # A stand-in for the system's libxcb with the functions it offers.
    headers = "".join(read(gen, "xcb", h) for h in ("xcb.h", "xcbext.h", "xproto.h"))
    offered = sorted(set(re.findall(r"\b(xcb_\w+)\s*\(", headers)))
    stub = os.path.join(work, "xcb.c")
    write(stub, "".join(f"void {f}(void) {{}}\n" for f in offered).encode())
    libxcb = os.path.join(work, "libxcb.so.1")
    run([cc, "-shared", "-fPIC", "-nostdlib", "-fno-builtin", "-w",
         "-Wl,-soname,libxcb.so.1", "-o", libxcb, stub])

    include = [f"-I{d}" for d in (gen, f"{gen}/xcb", xkb, f"{xkb}/include", f"{xkb}/src", f"{xkb}/src/xkbcomp")]

    def link(soname, files, script, against):
        # Without the place it is built in, which its asserts would name.
        run([cc, *CFLAGS, f"-ffile-prefix-map={work}=.", *include, *LDFLAGS, f"-Wl,-soname,{soname}",
             f"-Wl,--version-script={xkb}/{script}", "-o", os.path.join(out, soname),
             *files, *against])

    link(LIBS[0], [os.path.join(xkb, f) for f in core] + [parser], "xkbcommon.map", [])
    link(LIBS[1], [os.path.join(xkb, f) for f in x11] + [os.path.join(gen, "xcb/xkb.c")],
         "xkbcommon-x11.map", [os.path.join(out, LIBS[0]), libxcb])


def make_dir(*path):
    path = os.path.join(*path)
    os.makedirs(path, exist_ok=True)
    return path


def unpack_all(sources, out, work):
    return {name: unpack(archive(name, *sources[name], out), os.path.join(work, name))
            for name in sources}


def build(out, archs, sources_file=SOURCES):
    """Builds what is not there yet of each of `archs`; `made-from` tells."""
    sources = read_sources(sources_file)
    out = make_dir(os.path.abspath(out))
    log = os.path.join(out, "failed.log")
    if os.path.exists(log):
        os.remove(log)
    for arch in archs:
        cc = compiler(arch)
        made_from = sha256("\n".join([read(sources_file), read(__file__), run([cc, "--version"])]).encode())
        place = os.path.join(out, arch)
        stamp = os.path.join(place, "made-from")
        if (os.path.exists(stamp) and read(stamp) == made_from
                and all(os.path.exists(os.path.join(place, lib)) for lib in LIBS)):
            continue
        with tempfile.TemporaryDirectory(dir=out) as work:
            trees = unpack_all(sources, out, work)
            made = make_dir(work, "made")
            build_one(cc, sources, trees, work, made)
            make_dir(place)
            if os.path.exists(stamp):
                os.remove(stamp)
            for lib in LIBS:
                os.replace(os.path.join(made, lib), os.path.join(place, lib))
            write(stamp, made_from.encode())
        print(f"built libxkbcommon {sources['libxkbcommon'][0]} for {arch} into {place}")


# A keymap of one key, `a` and with Shift `A`.
KEYMAP = b"""xkb_keymap {
xkb_keycodes { <AC01> = 38; <LFSH> = 50; };
xkb_types { type "TWO" { modifiers = Shift; map[Shift] = 2; }; };
xkb_compat { };
xkb_symbols { key <AC01> { type = "TWO", [ a, A ] }; };
};"""


def check(out, archs):
    for arch in archs:
        for lib in LIBS:
            with open(os.path.join(out, arch, lib), "rb") as f:
                data = f.read()
            needs = max(number(v.decode()) for v in re.findall(rb"GLIBC_(\d[\d.]*)\0", data))
            if needs > GLIBC:
                raise Cannot(f"{lib} for {arch} needs glibc {'.'.join(map(str, needs))}")
        if arch != platform.machine():
            continue
        xkb = ctypes.CDLL(os.path.join(os.path.abspath(out), arch, LIBS[0]), ctypes.RTLD_GLOBAL)
        # Loads only when the system's libxcb has every function it calls.
        x11 = ctypes.CDLL(os.path.join(os.path.abspath(out), arch, LIBS[1]))
        assert x11.xkb_x11_keymap_new_from_device
        for f in ("xkb_context_new", "xkb_keymap_new_from_string", "xkb_state_new"):
            getattr(xkb, f).restype = ctypes.c_void_p
        context = ctypes.c_void_p(xkb.xkb_context_new(0))
        keymap = ctypes.c_void_p(xkb.xkb_keymap_new_from_string(context, KEYMAP, 1, 0))
        state = ctypes.c_void_p(xkb.xkb_state_new(keymap)) if keymap else None
        if not state:
            raise Cannot(f"{LIBS[0]} for {arch} does not read a keymap")
        plain = xkb.xkb_state_key_get_one_sym(state, 38)
        xkb.xkb_state_update_mask(state, 1, 0, 0, 0, 0, 0)
        if (plain, xkb.xkb_state_key_get_one_sym(state, 38)) != (ord("a"), ord("A")):
            raise Cannot(f"{LIBS[0]} for {arch} reads a keymap wrongly")
        print(f"the libraries for {arch} load and work here")
    print(f"the libraries for {' and '.join(archs)} run on glibc {'.'.join(map(str, GLIBC))}")


def newest(name):
    """The newest release of a source; betas do not count."""
    if name == "libxkbcommon":
        found = run([tool("git"), "ls-remote", "--tags", XKBCOMMON])
        versions = re.findall(r"refs/tags/xkbcommon-(\d+(?:\.\d+)+)$", found, re.M)
    else:
        folder = URLS[name].rsplit("/", 1)[0] + "/"
        found = fetch(folder).decode("utf-8", "replace")
        versions = re.findall(rf'href="{name}-(\d+(?:\.\d+)+)\.tar\.xz"', found)
    if not versions:
        raise Cannot(f"no versions of {name} found")
    return max(versions, key=number)


def signed_by_xorg(path, url):
    """Holds an archive of X.Org to the signature published next to it."""
    gpg = tool("gpg")
    with tempfile.TemporaryDirectory() as home:
        for key in XORG_KEYS:
            write(os.path.join(home, key), fetch(KEYSERVER + key))
            subprocess.run([gpg, "--homedir", home, "--batch", "-q", "--import", os.path.join(home, key)],
                           stderr=subprocess.DEVNULL, check=False)
        sig = os.path.join(home, "sig")
        write(sig, fetch(url + ".sig"))
        said = subprocess.run([gpg, "--homedir", home, "--batch", "--status-fd", "1", "--verify", sig, path],
                              stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                              universal_newlines=True, check=False)
    # The last word of VALIDSIG is the primary key.
    valid = re.search(r"^\[GNUPG:\] VALIDSIG .* (\w+)$", said.stdout, re.M)
    if said.returncode != 0 or not valid or valid.group(1) not in XORG_KEYS:
        raise Wrong(f"{url} is not signed by a key X.Org releases are signed with")


def same_at_homebrew(name, version, sha):
    """libxkbcommon signs neither its tags nor its archives: what GitHub gives
    has to be what Homebrew fetched and recorded for the same version."""
    stable = json.loads(fetch(f"https://formulae.brew.sh/api/formula/{name}.json"))["urls"]["stable"]
    if stable["url"] != URLS[name].format(version):
        raise Cannot(f"{name} {version} is out, but Homebrew has no checksum of it yet to compare with")
    if stable["checksum"] != sha:
        raise Wrong(f"{name} {version} is not the file Homebrew has: {sha}, not {stable['checksum']}")


def notices(sources, trees):
    """THIRD-PARTY-LICENSES, from the licences in the sources."""
    xkb = read(trees["libxkbcommon"], "LICENSE")
    # What follows is of test data, which is in no library.
    end = "END OF SOFTWARE COPYRIGHT/LICENSE STATEMENTS"
    if end not in xkb:
        raise Cannot("libxkbcommon's LICENSE is not laid out as before")
    xml = re.search(r"<!--\n(.*?)-->", read(trees["xcb-proto"], "src/xkb.xml"), re.S)
    if not xml:
        raise Cannot("xcb-proto's xkb.xml has no licence")
    parts = [
        ("libxkbcommon", "LICENSE", xkb[:xkb.index(end) + len(end)]),
        ("libxcb", "COPYING", read(trees["libxcb"], "COPYING")),
        ("xcb-proto", "COPYING", read(trees["xcb-proto"], "COPYING")),
        ("xcb-proto", "src/xkb.xml", xml.group(1)),
    ]
    text = ("The Floe programs for Linux carry libxkbcommon and libxkbcommon-x11, the latter\n"
            "with the XKEYBOARD part of libxcb, for systems without them. They are unchanged,\n"
            "and under the licenses below. `make update` writes this file\n"
            "(scripts/xkb/xkb.py).\n")
    for name, file, said in parts:
        text += f"\n{'=' * 79}\n{name} {sources[name][0]}, {file}\n{'=' * 79}\n\n{said.strip()}\n"
    return text.encode()


def update(out, check_command):
    old = read_sources(SOURCES)
    new = {name: newest(name) for name in old}
    moved = [n for n in old if number(new[n]) > number(old[n][0])]
    if not moved:
        print("the libraries the Linux program carries are the newest: "
              + ", ".join(f"{n} {v}" for n, (v, _) in old.items()))
        return
    make_dir(out)
    with tempfile.TemporaryDirectory(dir=out) as work:
        sources = dict(old)
        for name in moved:
            url = URLS[name].format(new[name])
            data = fetch(url)
            path = os.path.join(work, name + ".tar")
            write(path, data)
            sha = sha256(data)
            if name == "libxkbcommon":
                same_at_homebrew(name, new[name], sha)
            else:
                signed_by_xorg(path, url)
            sources[name] = (new[name], sha)
        text = read(SOURCES)
        for name in moved:
            text = text.replace(" ".join((name, *old[name])), " ".join((name, *sources[name])))
        candidate = os.path.join(out, "sources.candidate")
        write(candidate, text.encode())
        try:
            if read_sources(candidate) != sources:
                raise Wrong(f"{SOURCES} is not laid out as before")
            said = notices(sources, unpack_all(sources, out, work))
            print("checking " + ", ".join(f"{n} {sources[n][0]}" for n in moved) + " ...", flush=True)
            command = [a.replace("{}", candidate) for a in check_command]
            if subprocess.run(command, check=False).returncode != 0:
                raise Cannot("the new versions do not build or run (above)")
        finally:
            os.remove(candidate)
    before = [(p, open(p, "rb").read()) for p in (NOTICES, SOURCES)]
    try:
        write(NOTICES, said)
        write(SOURCES, text.encode())
    except BaseException:
        for path, data in before:
            write(path, data)
        raise
    for name in moved:
        print(f"{name} {old[name][0]} -> {sources[name][0]}")


def main(args):
    command, out, *rest = args if len(args) > 2 else ("", "")
    try:
        if command == "build":
            named = [a[len("--sources="):] for a in rest if a.startswith("--sources=")]
            build(out, [a for a in rest if not a.startswith("--")], *named)
        elif command == "check":
            check(out, rest)
        elif command == "update":
            try:
                update(out, rest)
            except Cannot as e:
                print(f"the libraries the Linux program carries stay as they are: {e}", file=sys.stderr)
        else:
            print(__doc__, file=sys.stderr)
            return 2
    except Cannot as e:
        log = os.path.join(os.path.abspath(out), "failed.log")
        if e.whole:
            write(log, e.whole.encode())
        print(f"cannot make libxkbcommon: {e}" + (f" ({log})" if e.whole else ""), file=sys.stderr)
        return CANNOT
    except Wrong as e:
        print(f"stopped: {e}", file=sys.stderr)
        return WRONG
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
