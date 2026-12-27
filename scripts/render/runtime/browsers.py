"""Link both Playwright clients to the distro Chromium in the offline image."""
import json
from pathlib import Path
import playwright

for base in (Path(playwright.__file__).parent / "driver/package", Path("node_modules/playwright-core")):
    manifest = json.loads((base / "browsers.json").read_text())
    for item in manifest["browsers"]:
        if item["name"] not in ("chromium", "chromium-headless-shell"):
            continue
        target = Path("/opt/browsers") / (item["name"].replace("-", "_") + "-" + item["revision"])
        for rel in ("chrome-linux/chrome", "chrome-linux64/chrome",
                    "chrome-linux/headless_shell", "chrome-headless-shell-linux64/chrome-headless-shell"):
            binary = target / rel
            binary.parent.mkdir(parents=True, exist_ok=True)
            if not binary.exists():
                binary.symlink_to("/opt/runtime/chromium-gpu")
