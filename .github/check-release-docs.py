"""Check packaged README links and images using PowerShell's Markdown renderer."""

import subprocess
import sys
from html.parser import HTMLParser
from pathlib import Path
from urllib.parse import unquote, urlsplit


class ReadmeLinks(HTMLParser):
    def __init__(self):
        super().__init__()
        self.targets = set()

    def handle_starttag(self, tag, attrs):
        for name, value in attrs:
            if not value:
                continue
            if (tag, name) in {("a", "href"), ("img", "src"), ("source", "src")}:
                self.targets.add(value)
            elif tag in {"img", "source"} and name == "srcset":
                for candidate in value.split(","):
                    fields = candidate.split()
                    if fields:
                        self.targets.add(fields[0])


def check_readmes(root):
    broken = []
    for name in ("README.md", "README.zh-CN.md"):
        html = subprocess.run(
            ["pwsh", "-NoProfile", "-NonInteractive", "-Command",
             f"$ErrorActionPreference = 'Stop'; (ConvertFrom-Markdown -LiteralPath '{name}').Html"],
            cwd=root, stdout=subprocess.PIPE, encoding="utf-8", check=True,
        ).stdout
        links = ReadmeLinks()
        links.feed(html)
        links.close()
        for target in sorted(links.targets):
            url = urlsplit(target)
            if url.scheme or url.netloc or not url.path:
                continue
            path = (root / unquote(url.path)).resolve()
            if not path.is_relative_to(root) or not path.exists():
                broken.append(f"{name}: {target}")
    return broken


if __name__ == "__main__":
    root = Path(sys.argv[1]).resolve(strict=True)
    if (root / "Cargo.toml").exists():
        sys.exit("The prebuilt package must omit Cargo.toml so sync-plugin.ps1 selects agyrs.exe.")
    missing = check_readmes(root)
    if missing:
        sys.exit("Broken local release links:\n" + "\n".join(missing))
    print("Local links and images in both release READMEs verified.")
