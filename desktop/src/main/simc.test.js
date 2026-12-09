const test = require("node:test");
const assert = require("node:assert");
const { autoUpdateBranches, createSimcController } = require("./simc");

const settings = (values) => (key, fallback) => (key in values ? values[key] : fallback);
const both = [{ type: "weekly" }, { type: "nightly" }];

test("each switch updates its own branch", () => {
  assert.deepStrictEqual(
    autoUpdateBranches(settings({ simc_auto_update: true, simc_use_nightly: true }), both),
    ["weekly", "nightly"]
  );
  assert.deepStrictEqual(
    autoUpdateBranches(settings({ simc_auto_update: false, simc_use_nightly: true }), both),
    ["nightly"]
  );
  assert.deepStrictEqual(
    autoUpdateBranches(settings({ simc_auto_update: true, simc_use_nightly: false }), both),
    ["weekly"]
  );
});

test("a branch that is not installed is not installed by auto-update", () => {
  assert.deepStrictEqual(
    autoUpdateBranches(settings({ simc_use_nightly: true }), [{ type: "weekly" }]),
    ["weekly"]
  );
});

test("defaults keep Weekly up to date and leave Nightly alone", () => {
  assert.deepStrictEqual(autoUpdateBranches(settings({}), both), ["weekly"]);
});

test("remove only deletes an installed version's own folder", async () => {
  const fs = require("node:fs");
  const os = require("node:os");
  const path = require("node:path");
  const { BINARY_NAME } = require("../../scripts/download-simc");
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "simc-remove-"));
  const simcDir = path.join(root, "simc");
  const installed = path.join(simcDir, "weekly-2026-12-02");
  const outside = path.join(root, "outside");
  fs.mkdirSync(installed, { recursive: true });
  fs.writeFileSync(path.join(installed, BINARY_NAME), "");
  fs.mkdirSync(outside);

  const handlers = {};
  const ipcMain = { handle: (name, fn) => (handlers[name] = fn) };
  createSimcController(ipcMain, { getSimcDir: () => simcDir }, {}, () => null).registerIpcHandlers();
  const remove = (tag) => handlers["simc:remove-version"](null, tag);

  assert.strictEqual((await remove("../outside")).success, false);
  assert.ok(fs.existsSync(outside));
  assert.strictEqual((await remove("weekly-2026-12-02")).success, true);
  assert.ok(!fs.existsSync(installed));
});
