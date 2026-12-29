// A worker that hashes blocks, so that the page stays quick.
let ready;
const load = () => ready ??= WebAssembly.instantiateStreaming(fetch('/trove.wasm')).then(m => {
  const x = m.instance.exports;
  return { x, at: x.alloc(4194304), out: x.alloc(32) };
});
onmessage = async ({ data: { id, blob, bytes } }) => {
  try {
    const { x, at, out } = await load();
    const b = new Uint8Array(bytes ?? await blob.arrayBuffer());
    new Uint8Array(x.memory.buffer, at, b.length).set(b);
    x.hash(at, b.length, out);
    const hash = Array.from(new Uint8Array(x.memory.buffer, out, 32), v => v.toString(16).padStart(2, '0')).join('');
    postMessage({ id, hash });
  } catch (e) {
    postMessage({ id, error: String(e?.message ?? e) });
  }
};
