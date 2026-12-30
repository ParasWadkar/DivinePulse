/**
 * The browser's own debugging protocol, over a pair of pipes.
 *
 * Pipes rather than a port because loading an extension is refused over a
 * port, which any other program on the machine could connect to.
 */
export class Devtools {
  constructor(child) {
    this.out = child.stdio[3];
    this.nextId = 1;
    this.waiting = new Map();
    let held = Buffer.alloc(0);
    child.stdio[4].on("data", (chunk) => {
      held = Buffer.concat([held, chunk]);
      for (let end = held.indexOf(0); end >= 0; end = held.indexOf(0)) {
        const message = JSON.parse(held.subarray(0, end).toString("utf8"));
        held = held.subarray(end + 1);
        const pending = this.waiting.get(message.id);
        if (!pending) continue;
        this.waiting.delete(message.id);
        if (message.error) pending.reject(new Error(message.error.message));
        else pending.resolve(message.result);
      }
    });
  }

  send(method, params = {}, sessionId = undefined) {
    const id = this.nextId++;
    this.out.write(JSON.stringify({ id, method, params, sessionId }) + "\0");
    return new Promise((resolve_, reject) => {
      this.waiting.set(id, { resolve: resolve_, reject });
      setTimeout(() => {
        if (this.waiting.delete(id)) reject(new Error(`${method} timed out`));
      }, 30_000);
    });
  }

  /** Opens an address in a tab of its own, and returns how to run code in it. */
  async open(url) {
    const { targetId } = await this.send("Target.createTarget", { url });
    return this.attach(targetId);
  }

  /** The same for an extension's background script, which has to be awake. */
  async background(id) {
    const { targetInfos } = await this.send("Target.getTargets");
    const worker = targetInfos.find((t) => t.type === "service_worker" && t.url.includes(id));
    return worker ? this.attach(worker.targetId) : null;
  }

  async attach(targetId) {
    const { sessionId } = await this.send("Target.attachToTarget", { targetId, flatten: true });
    return async (expression) => {
      const { result, exceptionDetails } = await this.send(
        "Runtime.evaluate",
        { expression, awaitPromise: true, returnByValue: true, userGesture: true },
        sessionId,
      );
      if (exceptionDetails) throw new Error(exceptionDetails.text);
      return result.value;
    };
  }
}
