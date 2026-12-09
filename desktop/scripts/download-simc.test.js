const assert = require("node:assert/strict");
const { test } = require("node:test");
const { newestTag } = require("./download-simc");

const refs = (...names) => names.map((name) => ({ ref: `refs/tags/${name}` }));

test("the newest tag wins whatever order GitHub returns them in", () => {
  const tags = refs("weekly-2026-11-30-76395bc", "weekly-2026-12-02-c4f01f1", "weekly-2026-11-23-c8b1d63");
  assert.equal(newestTag(tags, "weekly-"), "weekly-2026-12-02-c4f01f1");
});

test("only tags of the asked branch count", () => {
  const tags = refs("weekly-2026-12-02-c4f01f1", "nightly-2026-12-01-76395bc");
  assert.equal(newestTag(tags, "nightly-"), "nightly-2026-12-01-76395bc");
  assert.equal(newestTag(refs("weekly-2026-12-02-c4f01f1"), "nightly-"), null);
  assert.equal(newestTag([], "weekly-"), null);
});

test("anything but a release tag is refused before it reaches the disk or a shell", async () => {
  const fs = require("node:fs");
  const os = require("node:os");
  const path = require("node:path");
  const { installVersion } = require("./download-simc");
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "simc-test-"));
  for (const tag of ['weekly-2026-12-02" && touch pwned && "', "../../evil", "v1.2.3", undefined]) {
    await assert.rejects(
      installVersion(dir, { tag, assetUrl: "https://127.0.0.1:1/simc" }),
      /Not a SimC release tag/
    );
  }
  assert.deepEqual(fs.readdirSync(dir), []);
});

test("both release tag formats get past the tag check", async () => {
  const fs = require("node:fs");
  const os = require("node:os");
  const path = require("node:path");
  const { installVersion } = require("./download-simc");
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "simc-test-"));
  for (const tag of ["weekly-2026-12-02", "nightly-2026-12-01-76395bc"]) {
    // Nothing listens on port 1, so the download is where it stops.
    await assert.rejects(
      installVersion(dir, { tag, assetUrl: "https://127.0.0.1:1/simc" }),
      (err) => !/Not a SimC release tag/.test(err.message)
    );
  }
});
