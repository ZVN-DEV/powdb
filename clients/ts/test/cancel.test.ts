/**
 * Stopping a query in flight, and reporting honestly what
 * happened to every request the stop touched.
 *
 * Run through package.json to start a disposable PowDB server:
 *   npm run test:cancel
 *
 * The server stops a running statement when its connection closes. Before
 * this, an aborted signal only rejected the promise: the socket stayed open,
 * the server kept running a slow join, and there was no way to close one
 * busy connection short of `close()`. These tests drive a real server.
 */

import { Client, isPowDBError, type PowDBError } from "../src/index.js";
import { strict as assert } from "node:assert";

const HOST = process.env.POWDB_HOST ?? "127.0.0.1";
const PORT = Number(process.env.POWDB_PORT ?? "15433");

let passed = 0;
let failed = 0;
const failures: string[] = [];

async function test(name: string, fn: () => Promise<void>) {
  try {
    await fn();
    passed++;
    console.log(`  ✓ ${name}`);
  } catch (err: any) {
    failed++;
    failures.push(`${name}: ${err.message}`);
    console.log(`  ✗ ${name}`);
    console.log(`    ${err.stack ?? err.message}`);
  }
}

const sleep = (ms: number) => new Promise<void>((r) => setTimeout(r, ms));

const P = `C${Date.now().toString(36)}`;
const VER = `${P}_Ver`;
const GRP = `${P}_Grp`;
const PROBE = `${P}_Probe`;
const ROWS = 2_500;

/**
 * Arithmetic around each equality key defeats hash-join key extraction, so
 * every join runs the cancellation-polled nested loop. Each join stays under
 * the server's default nested-loop pair cap (6.4M pairs) and costs a release
 * build roughly half a second; chaining twelve keeps it busy for several
 * seconds, far past the point where the tests stop it.
 */
const SLOW_JOINS = 12;
const SLOW = [
  `${VER} as v`,
  ...Array.from({ length: SLOW_JOINS }, (_, i) => {
    const prev = i === 0 ? "v.id" : `j${i - 1}.version_id`;
    return `join ${GRP} as j${i} on ${prev} + 0 = j${i}.version_id`;
  }),
  `{ v.id }`,
].join(" ");

function asPowDBError(err: unknown): PowDBError {
  assert.ok(isPowDBError(err), `expected a PowDBError, got ${err}`);
  return err as PowDBError;
}

/**
 * Settle a promise into its rejection, failing the test if it resolves. The
 * returned promise is marked handled, so a test that fails before awaiting it
 * reports its own failure instead of crashing the suite.
 */
function rejection(p: Promise<unknown>): Promise<PowDBError> {
  const settled = p
    .then(
      (value) => ({ ok: true as const, value }),
      (error: unknown) => ({ ok: false as const, error }),
    )
    .then((outcome) => {
      assert.ok(!outcome.ok, "expected the request to reject");
      return asPowDBError(outcome.error);
    });
  settled.catch(() => {});
  return settled;
}

async function connect(opts: { closeOnAbort?: boolean; maxInFlight?: number } = {}) {
  return Client.connect({ host: HOST, port: PORT, ...opts });
}

async function count(client: Client, query: string): Promise<number> {
  const result = await client.query(query);
  assert.equal(result.kind, "scalar");
  return Number(result.kind === "scalar" ? result.value : NaN);
}

/**
 * Wait until a write on another connection is blocked behind `reader`'s
 * running read: the read holds the engine's shared lock for its whole run,
 * so a writer cannot get in until it ends. Returns the pending write wrapped
 * in an object, because an async function that returned the promise itself
 * would adopt it and wait for the write to finish.
 */
async function blockedWrite(writer: Client, id: number): Promise<{ done: Promise<unknown> }> {
  const write = writer.query(`insert ${PROBE} { id := ${id} }`);
  const early = await Promise.race([
    write.then(() => "finished"),
    sleep(400).then(() => "blocked"),
  ]);
  assert.equal(
    early,
    "blocked",
    "the slow read finished (or never held the engine) before the abort, so this proves nothing",
  );
  return { done: write };
}

async function main() {
  console.log(`\nConnecting to ${HOST}:${PORT}...`);
  const setup = await connect();
  await setup.query(`type ${VER} { required id: int }`);
  await setup.query(`type ${GRP} { required version_id: int }`);
  await setup.query(`type ${PROBE} { required id: int }`);
  const batch = 500;
  for (let start = 0; start < ROWS; start += batch) {
    const ids = Array.from({ length: Math.min(batch, ROWS - start) }, (_, i) => start + i);
    await setup.query(`insert ${VER} ${ids.map((id) => `{ id := ${id} }`).join(", ")}`);
    await setup.query(
      `insert ${GRP} ${ids.map((id) => `{ version_id := ${id} }`).join(", ")}`,
    );
  }
  console.log("Cancellation");

  await test("closeOnAbort stops a slow read on the server within a second", async () => {
    const reader = await connect({ closeOnAbort: true });
    const writer = await connect();
    const closed = new Promise<void>((resolve) => reader.once("close", () => resolve()));
    const ctrl = new AbortController();
    const slow = rejection(reader.query(SLOW, { signal: ctrl.signal }));
    // A write pipelined behind the read on the same connection.
    const behind = rejection(reader.query(`insert ${PROBE} { id := 1 }`));
    await sleep(300);
    const write = await blockedWrite(writer, 2);

    const abortedAt = Date.now();
    ctrl.abort();
    const aborted = await slow;
    assert.equal(aborted.code, "aborted");
    assert.equal(aborted.outcomeUnknown, true, "the read was on the wire");

    // The writer gets in as soon as the server abandons the read.
    await write.done;
    const elapsed = Date.now() - abortedAt;
    assert.ok(elapsed < 1_000, `the server was still busy ${elapsed}ms after the abort`);

    // The request behind it was on the wire too: its outcome is unknown to
    // the client, which says so and never sends it again.
    const sibling = await behind;
    assert.equal(sibling.code, "closed");
    assert.equal(sibling.outcomeUnknown, true);
    await closed;
    const afterClose = await rejection(reader.query(`count(${PROBE})`));
    assert.equal(afterClose.code, "closed");
    assert.equal(afterClose.outcomeUnknown, false, "never sent, so known not to have run");

    // The server discarded the pipelined insert of a client that went away.
    assert.equal(await count(writer, `count(${PROBE} filter .id = 1)`), 0);
    assert.equal(await count(writer, `count(${PROBE} filter .id = 2)`), 1);
    await writer.close();
  });

  await test("destroy() stops a slow read and tells sent from unsent requests", async () => {
    const reader = await connect({ maxInFlight: 1 });
    const writer = await connect();
    const slow = rejection(reader.query(SLOW));
    // Waits client-side: the window holds one request.
    const queued = rejection(reader.query(`insert ${PROBE} { id := 3 }`));
    await sleep(300);
    const write = await blockedWrite(writer, 4);

    const destroyedAt = Date.now();
    reader.destroy(new Error("shutting down"));
    const sent = await slow;
    assert.equal(sent.code, "closed");
    assert.equal(sent.outcomeUnknown, true);
    assert.match(sent.message, /client was destroyed: shutting down/);
    const unsent = await queued;
    assert.equal(unsent.code, "closed");
    assert.equal(unsent.outcomeUnknown, false);

    await write.done;
    const elapsed = Date.now() - destroyedAt;
    assert.ok(elapsed < 1_000, `the server was still busy ${elapsed}ms after destroy()`);
    assert.equal(await count(writer, `count(${PROBE} filter .id = 3)`), 0);

    reader.destroy(); // idempotent
    await reader.close(); // and close() after it resolves
    await writer.close();
  });

  await test("the default abort keeps the connection and still flags a sent request", async () => {
    const reader = await connect();
    const ctrl = new AbortController();
    const pending = rejection(reader.query(`count(${VER})`, { signal: ctrl.signal }));
    ctrl.abort();
    const err = await pending;
    assert.equal(err.code, "aborted");
    assert.equal(err.outcomeUnknown, true, "the frame was written before the abort");
    // FIFO intact: the discarded reply does not leak into the next query.
    assert.equal(await count(reader, `count(${GRP})`), ROWS);
    await reader.close();
  });

  await test("aborting a request that was never written closes nothing", async () => {
    const reader = await connect({ closeOnAbort: true, maxInFlight: 1 });
    const first = reader.query(`count(${VER})`);
    const ctrl = new AbortController();
    const second = rejection(reader.query(`count(${GRP})`, { signal: ctrl.signal }));
    ctrl.abort();
    const err = await second;
    assert.equal(err.code, "aborted");
    assert.equal(err.outcomeUnknown, false, "it never left the client");
    const firstResult = await first;
    assert.equal(firstResult.kind, "scalar");
    assert.equal(await count(reader, `count(${GRP})`), ROWS, "the connection is still open");
    await reader.close();
  });

  await setup.query(`drop ${VER}`);
  await setup.query(`drop ${GRP}`);
  await setup.query(`drop ${PROBE}`);
  await setup.close();

  console.log("\n" + "═".repeat(50));
  console.log(`Results: ${passed} passed, ${failed} failed`);
  if (failures.length > 0) {
    console.log("\nFailures:");
    for (const f of failures) console.log(`  - ${f}`);
  }
  console.log("═".repeat(50));
  process.exit(failed > 0 ? 1 : 0);
}

main().catch((err) => {
  console.error("Test suite crashed:", err);
  process.exit(1);
});
