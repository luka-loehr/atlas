const { chromium } = require("playwright");
const { pathToFileURL } = require("node:url");

async function run() {
  const [, , entry, output, ...args] = process.argv;
  const browser = await chromium.launch({
    executablePath: process.env.CHROME,
    headless: false,
    args: ["--allow-file-access-from-files", ...args],
  });
  try {
    const page = await browser.newPage({
      viewport: {
        width: Number(process.env.ATLAS_WIDTH),
        height: Number(process.env.ATLAS_HEIGHT),
      },
    });
    let issue;
    page.on("pageerror", (e) => { issue = e; });
    await page.goto(pathToFileURL(entry).href, { waitUntil: "networkidle" });
    const details = await page.evaluate(async () => {
      await document.fonts.ready;
      await window.atlasReady;
      const gl = document.createElement("canvas").getContext("webgl2");
      const ext = gl?.getExtension("WEBGL_debug_renderer_info");
      const adapter = await navigator.gpu?.requestAdapter();
      return {
        renderer: ext && gl.getParameter(ext.UNMASKED_RENDERER_WEBGL),
        vendor: adapter?.info?.vendor,
        hardware: !!adapter && !adapter.info.isFallbackAdapter,
      };
    });
    console.log("ATLAS_BROWSER", JSON.stringify(details));
    if (issue) throw issue;
    if (!details.renderer || /swiftshader|llvmpipe/i.test(details.renderer)) {
      throw new Error("Hardware WebGL unavailable");
    }
    if (!details.hardware) throw new Error("Hardware WebGPU unavailable");
    await page.screenshot({path: output, type: "png"});
  } finally {
    await browser.close();
  }
}
run().catch((err) => { console.error(err); process.exitCode = 1; });
