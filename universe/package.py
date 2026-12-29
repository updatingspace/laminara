"""Package one PR build. No access to release credentials."""
import hashlib
import json
import os
from pathlib import Path
import plistlib
import re
import shutil
import subprocess
import sys
import tarfile


def package(engine, platform, target):
    sha = os.environ["SOURCE_SHA"]
    version = (engine / "UNIVERSE_VERSION").read_text().strip()
    if not re.fullmatch(r"[0-9a-f]{40}(?:[0-9a-f]{24})?", sha) or not re.fullmatch(r"\d+\.\d+\.\d+", version):
        raise ValueError("Invalid source revision or version")
    client = engine / "client"
    output = Path("dist")
    output.mkdir()
    ext = ".exe" if platform == "windows-x64" else ""
    executable = client / "target" / target / "release" / ("laminara" + ext)
    name = "UpdatingUniverse-" + platform
    if platform in ("mac-os", "mac-os-arm64"):
        app = engine / "Updating Universe.app"
        contents = app / "Contents"
        (contents / "MacOS").mkdir(parents=True)
        assets = contents / "Resources"
        assets.mkdir()
        shutil.copy2(executable, contents / "MacOS/laminara")
        shutil.copyfile(engine / "LICENSE", assets / "LICENSE.txt")
        shutil.copyfile(Path(__file__).with_name("icon.icns"), assets / "icon.icns")
        shutil.copyfile(os.environ["LAMINARA_CLIENT_CONFIG"], assets / "laminara.client.json")
        info = dict(CFBundleDisplayName="Updating Universe", CFBundleName="Updating Universe",
                    CFBundleIdentifier="com.updspace.universe", CFBundleExecutable="laminara",
                    CFBundleIconFile="icon", CFBundlePackageType="APPL", CFBundleInfoDictionaryVersion="6.0",
                    CFBundleShortVersionString=version, CFBundleVersion=version,
                    NSHighResolutionCapable=True, LSMinimumSystemVersion="11.0",
                    NSMicrophoneUsageDescription="Доступ к микрофону для голосового чата в игре.",
                    NSLocalNetworkUsageDescription="Обнаружение локальных игровых серверов.")
        (contents / "Info.plist").write_bytes(plistlib.dumps(info))
        subprocess.run(["codesign", "--force", "--sign", "-", "--entitlements",
                        client / "launcher/macos.entitlements", app], check=True)
        subprocess.run(["codesign", "--verify", "--strict", "--deep", app], check=True)
        artifact = output / (name + ".app.tar.gz")
        with tarfile.open(artifact, "w:gz") as archive:
            archive.add(app, arcname=app.name)
    else:
        artifact = output / (name + ext)
        shutil.copy2(executable, artifact)
    record = dict(version=version, platform=platform, source=sha, filename=artifact.name,
                  bytes=artifact.stat().st_size, sha256=hashlib.sha256(artifact.read_bytes()).hexdigest())
    print(json.dumps(record))
    (output / (platform + ".json")).write_text(json.dumps(record) + "\n")


if __name__ == "__main__":
    package(Path(sys.argv[1]), *sys.argv[2:])
