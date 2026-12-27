import { describe, expect, it, vi } from "vitest";
import { creatingPage } from "../src/html";
import { deleteShare, listShareIds, sweep } from "../src/store";

describe("R2 listing limits", () => {
  it("rejects a stuck cursor before deleting anything", async () => {
    const list = vi.fn(async () => ({
      truncated: true, cursor: "stuck", objects: [{ key: "s/id/share.json" }], delimitedPrefixes: [],
    }));
    const remove = vi.fn();
    const bucket = { list, delete: remove } as unknown as R2Bucket;
    await expect(deleteShare(bucket, "id")).rejects.toThrow("stalled");
    expect(list).toHaveBeenCalledTimes(2);
    expect(remove).not.toHaveBeenCalled();
    await expect(sweep(bucket, 0)).rejects.toThrow("stalled");
  });

  it("never reconciles against a partial listing", async () => {
    let calls = 0;
    const list = async () => ({ truncated: true, cursor: String(++calls), delimitedPrefixes: ["s/id/"] });
    await expect(listShareIds({ list } as unknown as R2Bucket)).rejects.toThrow("128 pages");
    expect(calls).toBe(128);
  });
});

// Run the actual inline script with a deterministic timer and no network.
function page(response: () => Response) {
  const html = creatingPage("test", "id", "", { ready: false });
  const script = html.match(/<script nonce="test">([\s\S]*?)<\/script>/)![1]!;
  const timer: (() => Promise<void>)[] = [];
  const node = { dataset: {}, style: {}, textContent: "" };
  const doc = { hidden: false, getElementById: () => node };
  const reload = vi.fn();
  const fetch = vi.fn(response);
  new Function("document", "location", "fetch", "setTimeout", script)(
    doc, { reload }, fetch, (fn: () => Promise<void>) => timer.push(fn),
  );
  return { timer, doc, reload, fetch, node };
}

describe("recipient progress polling", () => {
  it("pauses hidden tabs and ends immediately when ready", async () => {
    const p = page(() => Response.json({ ready: true }));
    p.doc.hidden = true;
    await p.timer.shift()!();
    expect(p.fetch).not.toHaveBeenCalled();
    p.doc.hidden = false;
    await p.timer.shift()!();
    expect(p.reload).toHaveBeenCalledOnce();
    expect(p.timer).toHaveLength(0);
  });

  it.each([[429, 5], [500, 5], [200, 1200]])("bounds HTTP %i requests at %i", async (status, limit) => {
    const p = page(() => Response.json({ ready: false }, { status }));
    for (let i = 0; i < limit; i++) await p.timer.shift()!();
    expect(p.fetch).toHaveBeenCalledTimes(limit);
    expect(p.timer).toHaveLength(0);
    expect(p.node.textContent).toContain("Refresh");
  });
});
