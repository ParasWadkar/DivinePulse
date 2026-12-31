// Holds down the real Alt key, for the chains that check it leaves a download
// to the browser.
//
// The real one because that is what is read: the browser tells an extension
// nothing about the keyboard, so the host asks Windows. It goes to whatever is
// in front at the time, so the chains do it only when given `--alt`.

import { spawn } from "node:child_process";

// Let go of when told to, or when this process ends, or after half a minute.
// A key left down would make a mess of everything typed afterwards.
const SCRIPT = `
Add-Type -Namespace Keys -Name Board -MemberDefinition '[DllImport("user32.dll")] public static extern void keybd_event(byte key, byte scan, uint flags, System.UIntPtr extra);'
$alt = [byte]0x12
try {
  [Keys.Board]::keybd_event($alt, 0, 0, [UIntPtr]::Zero)
  [Console]::Out.WriteLine("down"); [Console]::Out.Flush()
  $null = [Console]::In.ReadLineAsync().Wait(30000)
} finally {
  [Keys.Board]::keybd_event($alt, 0, 2, [UIntPtr]::Zero)
}`;

/** Presses Alt, and answers with how to let go of it. */
export async function holdAlt() {
  const child = spawn("powershell.exe", ["-NoProfile", "-NonInteractive", "-Command", SCRIPT], {
    stdio: ["pipe", "pipe", "ignore"],
  });
  const gone = new Promise((resolve) => child.once("exit", resolve));
  await Promise.race([new Promise((resolve) => child.stdout.once("data", resolve)), gone]);
  return async () => {
    child.stdin.end("\n");
    await gone;
  };
}
