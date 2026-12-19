import assert from "node:assert/strict";
import { EventEmitter } from "node:events";
import { PassThrough } from "node:stream";
import { test } from "node:test";
import { installExitConfirmation } from "./exit-confirmation.mjs";

function consoleFixture() {
  const input = new PassThrough();
  const signals = new EventEmitter();
  input.isTTY = true;
  input.isRaw = false;
  input.setRawMode = (mode) => { input.isRaw = mode; };
  let stops = 0;
  const restore = installExitConfirmation(() => stops++, { input, signals, output: new PassThrough() });
  return { input, signals, restore, stops: () => stops };
}

test("only a single y or Y followed by Enter confirms the active prompt", async () => {
  for (const yes of ["y\r", "Y\n", "y\r\n"]) {
    const { input, stops, restore } = consoleFixture();
    assert.equal(input.isRaw, true);
    input.write("y\r\x03");
    assert.equal(stops(), 0);
    input.write(yes[0]);
    assert.equal(stops(), 0);
    input.write(yes.slice(1) + "\x03y\r");
    assert.equal(stops(), 1);
    await restore();
    assert.equal(input.isRaw, false);
  }
});

test("cancellation keeps the service running and allows later confirmation", async () => {
  const { input, stops, restore } = consoleFixture();
  for (const other of ["", "n", "N", "yes", "YY", " y", "y ", "1", "是", "\x03", "\x04", "y\x03", "\x1b"]) {
    input.write("\x03" + other + "\ry\r");
    assert.equal(stops(), 0, JSON.stringify(other));
  }
  input.write("\x03Y\r");
  assert.equal(stops(), 1);
  await restore();
});

test("SIGINT prompts repeatedly and cleanup removes the handlers", async () => {
  const { input, signals, stops, restore } = consoleFixture();
  signals.emit("SIGINT");
  signals.emit("SIGINT");
  input.write("Y\r");
  assert.equal(stops(), 0);
  signals.emit("SIGINT");
  input.write("y\r");
  assert.equal(stops(), 1);
  await restore();
  assert.equal(signals.listenerCount("SIGINT"), 0);
  assert.equal(input.listenerCount("data"), 0);
});
