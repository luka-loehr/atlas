"""Run inside Blender. Each persistent worker owns one interleaved set of frames."""
import json
import sys
import time
from pathlib import Path

import bpy

sys.path.insert(0, str(Path(__file__).parent))
import checkpoint

worker = int(sys.argv[-2])
cfg = json.loads(sys.argv[-1])
scene = bpy.context.scene
if cfg["engine"] == "CYCLES":
    scene.render.engine = "CYCLES"
    prefs = bpy.context.preferences.addons["cycles"].preferences
    prefs.compute_device_type = "OPTIX"
    prefs.get_devices()
    for device in prefs.devices:
        device.use = device.type == "OPTIX"
    enabled = [device.name for device in prefs.devices if device.use]
    if not enabled:
        raise RuntimeError("no OptiX device was found")
    print("ATLAS_OPTIX", worker, enabled, flush=True)
    scene.cycles.device = "GPU"
    scene.cycles.samples = cfg["samples"]
    scene.cycles.use_denoising = cfg["denoiser"] != "NONE"
    if scene.cycles.use_denoising:
        scene.cycles.denoiser = cfg["denoiser"]
        scene.cycles.denoising_use_gpu = True
    scene.render.use_persistent_data = True
else:
    scene.render.engine = "BLENDER_EEVEE"
    if hasattr(scene.eevee, "taa_render_samples"):
        scene.eevee.taa_render_samples = cfg["samples"]
scene.render.resolution_x = cfg["width"]
scene.render.resolution_y = cfg["height"]
scene.render.resolution_percentage = 100
scene.render.fps = cfg["fps"]
scene.render.fps_base = 1
scene.render.use_file_extension = True
scene.render.use_border = False
scene.render.use_multiview = False
scene.render.image_settings.file_format = cfg["extension"].upper()
scene.render.image_settings.color_mode = "RGB"
scene.render.image_settings.color_depth = "8"
if cfg["keep"]:
    scene.render.image_settings.compression = 12

def target(frame):
    return Path(cfg["directory"]) / f"frame_{frame:04d}.{cfg['extension']}"


for frame in range(cfg["first"] + worker, cfg["last"] + 1, cfg["count"]):
    out = target(frame)
    if out.exists():
        continue
    if not cfg["keep"]:
        while target(frame - 2 * cfg["count"]).exists():
            time.sleep(0.01)
    scene.frame_set(frame)
    temp = (out.parent.parent if cfg["keep"] else out.parent) / f".worker-{worker}.{cfg['extension']}"
    scene.render.filepath = str(temp)
    result = bpy.ops.render.render(write_still=True)
    if "FINISHED" not in result or not temp.is_file():
        raise RuntimeError(f"render failed on frame {frame}")
    if cfg["keep"]:
        checkpoint.stamp(temp, cfg["source"], frame)
    temp.replace(out)
