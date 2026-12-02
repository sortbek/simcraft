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
