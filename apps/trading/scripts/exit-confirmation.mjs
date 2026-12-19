import { setImmediate } from "node:timers/promises";

// In a shared Windows console, a normal Ctrl+C also interrupts cmd, Rust and Next.js.
// Read it as a key in the launcher, before any of those processes can start shutdown.
export function installExitConfirmation(stop, { input = process.stdin, output = process.stdout, signals = process } = {}) {
  const wasRaw = input.isRaw;
  let answer = null;
  let confirmed = false;

  function cancel() {
    answer = null;
    output.write("\n已取消退出，服务继续运行。\n");
  }

  function interrupt() {
    if (confirmed) return;
    if (answer !== null) return cancel();
    answer = "";
    output.write("\n确认停止服务？仅输入 y 或 Y 并回车退出，其他输入取消 [y/N] ");
  }

  function read(chunk) {
    for (const key of chunk.toString()) {
      if (confirmed) return;
      if (key === "\x03") {
        interrupt();
      } else if (answer !== null) {
        if (answer === "" && (key === "y" || key === "Y")) {
          answer = key;
          output.write(key);
        } else if (answer !== "" && (key === "\r" || key === "\n")) {
          confirmed = true;
          output.write("\n正在停止服务。\n");
          stop();
        } else {
          cancel();
        }
      }
    }
  }

  if (input.isTTY) input.setRawMode(true);
  signals.on("SIGINT", interrupt);
  input.on("data", read);
  return async () => {
    signals.off("SIGINT", interrupt);
    input.off("data", read);
    input.pause();
    if (input.isTTY) {
      // Let the pending console read stop before changing modes on Windows.
      await setImmediate();
      input.setRawMode(wasRaw);
    }
  };
}
