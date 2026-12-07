#!/usr/bin/env python3
"""Build the Local portal using the existing XREAL Plex screen and the shared keyboard (third_party/xreal-kbd).

The portal is the xreal-plex client at a pinned commit plus `local.inc`: a
"YouTube Local" mode that runs /usrdata/opt/packages/youtube-local/xreal-yt
(yt-dlp on the glasses + xreal_miniplay) instead of talking to the NAS service.

On a Mac there is usually no aarch64 sysroot. When `--sysroot` has no include/
directory the script falls back to `zig cc` (zig ships the glibc headers) and
still links against the glibc 2.17 stub libraries, so the binary runs on the
device's glibc 2.25.
"""
import argparse
from pathlib import Path
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parent
BASE = "7ff80822cececf0d4726de44da978ddebb91e726"

MAIN_HEAD = "int main(int argc, char **argv) {"
YOUTUBE_BRANCH = '    if (argc > 1 && !strcmp(argv[1], "--youtube")) {'
BROWSER_CALL = "    browser();"
# Strings that only exist when local.inc really made it into the binary.
MARKERS = [b"YouTube Local", b"Search YouTube", b"login-portal", b"SponsorBlock: on"]


def replace_once(text, old, new, what):
    if text.count(old) != 1:
        raise SystemExit(f"cannot patch {what}: expected exactly one match, found {text.count(old)}")
    return text.replace(old, new, 1)


def zig_wrapper(work):
    """zig cc accepts -mcpu=cortex_a53 and its lld rejects --fix-cortex-a53-843419."""
    wrapper = work / "zig-clang"
    wrapper.write_text(
        "#!/bin/sh\n"
        'args=""\n'
        'for a in "$@"; do\n'
        "    case \"$a\" in\n"
        "        -mcpu=cortex-a53) a=-mcpu=cortex_a53 ;;\n"
        "        -Wl,--fix-cortex-a53-843419) continue ;;\n"
        "    esac\n"
        "    args=\"$args $(printf '%s' \"$a\" | sed \"s/'/'\\\\\\\\''/g\" | sed \"s/^/'/;s/$/'/\")\"\n"
        "done\n"
        "eval exec zig cc $args\n"
    )
    wrapper.chmod(0o755)
    return wrapper


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("upstream", type=Path, help="Local clone of xreal-plex")
    parser.add_argument("--sysroot", default="/usr/aarch64-linux-gnu")
    parser.add_argument("--clang", default="clang")
    parser.add_argument("--nm", default="llvm-nm")
    parser.add_argument("--strip", default="llvm-strip")
    parser.add_argument("--output", type=Path, default=ROOT.parent / "target/xreal_plex-local")
    args = parser.parse_args()
    output = args.output.resolve()
    output.parent.mkdir(parents=True, exist_ok=True)

    clang, nm, sysroot = args.clang, args.nm, args.sysroot
    with tempfile.TemporaryDirectory() as workdir:
        work = Path(workdir)
        if not (Path(sysroot) / "include").is_dir():
            if shutil.which("zig") is None:
                raise SystemExit("no aarch64 sysroot and no zig: pass --sysroot or install zig")
            clang = str(zig_wrapper(work))
            sysroot = str(work / "empty-sysroot")
            (work / "empty-sysroot" / "include").mkdir(parents=True, exist_ok=True)
        nm_tool = shutil.which(nm) or next(
            (candidate for candidate in ("/opt/homebrew/opt/llvm/bin/llvm-nm", "/usr/local/opt/llvm/bin/llvm-nm")
             if Path(candidate).exists()),
            nm,
        )

        source = work / "src-tree"
        source.mkdir()
        archive = work / "upstream.tar"
        with archive.open("wb") as file:
            subprocess.run(["git", "-C", str(args.upstream), "archive", BASE], stdout=file, check=True)
        subprocess.run(["tar", "-xf", str(archive), "-C", str(source)], check=True)
        shutil.copyfile(ROOT / "local.inc", source / "src/local.inc")
        # The keyboard is the shared one (submodule davnozdu/xreal-kbd), not the copy in the pinned xreal-plex.
        kbd = ROOT.parent / "third_party/xreal-kbd"
        if not (kbd / "kbd.c").exists():
            raise SystemExit("third_party/xreal-kbd is empty: git submodule update --init")
        for name in ("kbd.c", "kbd.h"):
            shutil.copyfile(kbd / name, source / "src" / name)

        # Google hands the TV device flow its activation page at google.com/device:
        # youtube.com/activate rejects codes issued by the Cobalt client.
        ui = source / "src/ui.c"
        ui_text = ui.read_text()
        ui_text = replace_once(
            ui_text,
            'ui_login_site = "youtube.com/activate";',
            'ui_login_site = "google.com/device";',
            "login site hint",
        )
        ui.write_text(ui_text)

        # The cloud entry and the local bridge must not fight over one config:
        # the path comes from the environment when the launcher sets it.
        plex_c = source / "src/plex.c"
        plex_text = plex_c.read_text()
        plex_text = replace_once(
            plex_text,
            '    FILE *f = fopen(YT_CONF, "r");',
            '    const char *yt_conf = getenv("XREAL_YT_CONF");\n'
            '    if (!yt_conf) yt_conf = YT_CONF;\n'
            '    FILE *f = fopen(yt_conf, "r");',
            "youtube config path",
        )
        plex_c.write_text(plex_text)

        path = source / "src/main.c"
        text = path.read_text()
        text = replace_once(
            text,
            MAIN_HEAD,
            '#include "local.inc"\n\nint main(int argc, char **argv) {\n    int local_youtube = 0;',
            "main entry",
        )
        text = replace_once(
            text,
            YOUTUBE_BRANCH,
            '    if (argc > 1 && !strcmp(argv[1], "--youtube-local")) {\n'
            '        local_youtube = 1;\n'
            '        ui_set_youtube();\n'
            '        ui_brand = "YouTube Local";\n'
            '        pid_file = "/tmp/xreal_youtube_local.pid";\n'
            '    } else if (argc > 1 && !strcmp(argv[1], "--youtube")) {',
            "--youtube-local branch",
        )
        text = replace_once(
            text,
            BROWSER_CALL,
            "    if (local_youtube) local_browser();\n    else browser();",
            "browser call",
        )
        path.write_text(text)

        subprocess.run(
            ["python3", str(source / "build.py"), "--sysroot", sysroot, "--clang", clang,
             "--nm", nm_tool, "--output", str(output)],
            check=True,
        )

    data = output.read_bytes()
    missing = [marker.decode() for marker in MARKERS if marker not in data]
    if missing:
        raise SystemExit(f"local mode is not in the binary (missing {', '.join(missing)})")
    strip = shutil.which(args.strip) or next(
        (candidate for candidate in ("/opt/homebrew/opt/llvm/bin/llvm-strip", "/usr/local/opt/llvm/bin/llvm-strip")
         if Path(candidate).exists()),
        None,
    )
    if strip:
        subprocess.run([strip, str(output)], check=True)
    else:
        print("warning: llvm-strip not found, the binary keeps its debug info")
    print(f"Built {output} ({output.stat().st_size} bytes), local mode present")


if __name__ == "__main__":
    main()
