// Trusted host module. Takes the already verified payload as UTF-8 bytes.
// No React import resolution, scheduling, root creation or platform bridge here.
export function elementFromV1(React, bytes) {
  function fail() { throw new Error("invalid frontend/v1"); }
  if (!(bytes instanceof Uint8Array) || bytes.byteLength > 262144) fail();
  const events = JSON.parse(new TextDecoder("utf-8", {fatal:true}).decode(bytes));
  if (!Array.isArray(events) || events[0] !== 1 || events.length > 1025) fail();
  const stack = [], tags = new Set(["div","p","h2","span","strong"]);
  let root = null, slots = 0, nodes = 0, total = 0;
  const encoder = new TextEncoder();
  for (let i = 1; i < events.length; ++i) {
    const row = events[i];
    if (root !== null || !Array.isArray(row) || row.length !== 2) fail();
    const [op, val] = row, top = stack[stack.length - 1];
    if (typeof val !== "string") fail();
    if (op === "o") {
      if (!tags.has(val) || stack.length >= 32 || ++nodes > 512) fail();
      if (top && top.tag !== "div" && val !== "span" && val !== "strong") fail();
      stack.push({tag:val, children:[]});
    } else if (op === "t") {
      if (!top || stack.length >= 32 || ++nodes > 512 || ++slots > 64) fail();
      const size = encoder.encode(val).length;
      total += size;
      if (!val.trim() || size > 4096 || total > 32768 ||
          /[\u0000-\u001f\u007f-\u009f\u061c\u200e\u200f\u2028-\u202e\u2066-\u2069\ufeff\ud800-\udfff]/u.test(val)) fail();
      top.children.push(val);
    } else if (op === "c") {
      if (!top || top.tag !== val || !top.children.length) fail();
      stack.pop();
      const el = React.createElement(top.tag, null, ...top.children);
      if (stack.length) stack[stack.length - 1].children.push(el);
      else root = el;
    } else fail();
  }
  if (stack.length || root === null) fail();
  return root;
}
