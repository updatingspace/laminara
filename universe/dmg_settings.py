"""dmgbuild 2.0.0 settings for a verified macOS PR artifact."""
from pathlib import Path

app = Path(defines["app"]).resolve()
assert app.name == "Updating Universe.app" and app.is_dir()
format = "UDZO"
filesystem = "HFS+"
files = [str(app)]
symlinks = {"Applications": "/Applications"}
icon = str(app / "Contents/Resources/icon.icns")
background = str(Path(defines["background"]).resolve())
window_rect = ((190, 140), (640, 394))
icon_locations = {app.name: (156, 159), "Applications": (484, 159)}
icon_size = 92
text_size = 13
default_view = "icon-view"
show_toolbar = False
show_status_bar = False
show_pathbar = False
show_sidebar = False
show_tab_view = False
arrange_by = None
