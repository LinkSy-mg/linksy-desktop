#!/usr/bin/env python3
"""Make a Linksy.app stand alone: copy into it the Homebrew libraries, GStreamer plugins, icons and
translations it uses, and have its programs use those. For scripts/package-macos.sh --dmg.

Usage: scripts/standalone-macos.py Linksy.app"""
import os, re, shutil, subprocess, sys
from pathlib import Path

# Every element a pipeline names on macOS: each one's plugin goes in
ELEMENTS = """appsink appsrc audioconvert audioresample audiotestsrc audiobuffersplit autoaudiosink autoaudiosrc avdec_h264
avfvideosrc capssetter decodebin fakesink fdsink fdsrc gtk4paintablesink h264parse identity level osxaudiosink osxaudiosrc
queue rawaudioparse tee typefind videoconvert videorate videoscale videotestsrc volume vtdec vtenc_h264 x264enc""".split()
LANGUAGES = "de es fr it ja mg pt ru zh_CN".split()
# Said by every library the app gets; Linksy's own THIRD-PARTY-NOTICES covers the Rust ones
LICENSES = re.compile(r"(licen[sc]e|copying|copyright|notice)", re.I)


def run(*args):
    return subprocess.run(args, check=True, capture_output=True, text=True, env={**os.environ, "LC_ALL": "C", "LANGUAGE": "en"}).stdout


def uses(file):
    """The libraries `file` names, but the system's: as it names them, and where they are."""
    for line in run("otool", "-L", str(file)).splitlines()[1:]:
        name = line.strip().split(" (")[0]
        if name.startswith(("/usr/lib/", "/System/")):
            continue
        tries = [Path(name)]
        if name.startswith("@"):
            tail = name.split("/", 1)[1]
            tries = [file.parent / tail, BREW / "lib" / tail]
        found = next((t.resolve() for t in tries if t.exists()), None)
        if found is None:
            sys.exit(f"{file} needs {name}, which isn't here")
        if found != file.resolve():
            yield name, found


app = Path(sys.argv[1]).resolve() / "Contents"
BREW = Path(run("brew", "--prefix").strip())
frameworks, plugins, share = app / "Frameworks", app / "PlugIns/gstreamer", app / "Resources/share"
for folder in (frameworks, plugins):
    folder.mkdir(parents=True, exist_ok=True)

programs = [app / "MacOS/linksy-app", app / "MacOS/linksy-screen", app / "MacOS/linksy", app / "Helpers/LinksyService.app/Contents/MacOS/linksyd"]
elements = {}
for element in ELEMENTS:
    plugin = re.search(r"Filename\s+(\S+)", run("gst-inspect-1.0", element))
    if plugin:  # those of GStreamer's core are in its library
        elements[Path(plugin[1]).resolve()] = plugins / Path(plugin[1]).name

# Everything they use, and what that uses
copies, todo = {}, [*programs, *elements]
while todo:
    for _, library in uses(todo.pop()):
        if library not in copies:
            copies[library] = frameworks / library.name
            todo.append(library)
if len({c.name for c in copies.values()}) != len(copies):
    sys.exit("two libraries have the same name")
for source, copy in {**copies, **elements}.items():
    shutil.copyfile(source, copy)
    copy.chmod(0o755)

# They name each other by where they are in the app (the programs are linked to look there)
for source, copy in [*((p, p) for p in programs), *copies.items(), *elements.items()]:
    change = [a for name, library in uses(source) for a in ("-change", name, f"@rpath/{library.name}")]
    if copy not in programs:
        change += ["-id", f"@rpath/{copy.name}"]
    if change:
        subprocess.run(["install_name_tool", *change, str(copy)], check=True, stderr=subprocess.DEVNULL)

# What GTK reads: its settings' schemas, the icons (no cursors: macOS has its own), the translations
(share / "glib-2.0/schemas").mkdir(parents=True, exist_ok=True)
shutil.copy(BREW / "share/glib-2.0/schemas/gschemas.compiled", share / "glib-2.0/schemas/")
for theme in ("Adwaita", "hicolor"):
    (share / "icons" / theme).mkdir(parents=True, exist_ok=True)
    shutil.copy(BREW / "share/icons" / theme / "index.theme", share / "icons" / theme)
for part in ("symbolic", "scalable"):
    shutil.copytree(BREW / "share/icons/Adwaita" / part, share / "icons/Adwaita" / part, dirs_exist_ok=True)
for language in LANGUAGES:
    for domain in ("glib20", "gtk40", "libadwaita"):
        text = BREW / "share/locale" / language / "LC_MESSAGES" / f"{domain}.mo"
        if text.exists():
            (share / "locale" / language / "LC_MESSAGES").mkdir(parents=True, exist_ok=True)
            shutil.copy(text, share / "locale" / language / "LC_MESSAGES")

# Their licenses, one folder a package
for package in sorted({p.relative_to(BREW / "Cellar").parts[:2] for p in [*copies, *elements] if p.is_relative_to(BREW / "Cellar")}):
    texts = [f for f in (BREW / "Cellar" / Path(*package)).iterdir() if f.is_file() and LICENSES.search(f.name)]
    folder = app / "Resources/licenses" / package[0]
    folder.mkdir(parents=True, exist_ok=True)
    for text in texts:
        shutil.copy(text, folder)
    (folder / "SOURCE").write_text(f"{package[0]} {package[1]}, from Homebrew: https://formulae.brew.sh/formula/{package[0]}\n")

# Nothing may still name Homebrew's folder
left = [f"{copy.name}: {name}" for copy in [*programs, *copies.values(), *elements.values()] for name in re.findall(r"^\s+(/\S+) \(", run("otool", "-L", str(copy)), re.M) if not name.startswith(("/usr/lib/", "/System/"))]
if left:
    sys.exit("still from outside the app:\n" + "\n".join(left))
print(f"{len(copies)} libraries and {len(elements)} plugins in the app")
