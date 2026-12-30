// Source-only fixture for the existing browser test owner.
import {requiredRenderer} from "./react.mjs";
export function checkFrontendAdapter() {
  const mock = { createElement: (tag, props, ...children) => ({tag, props, children}) };
  const encode = text => new TextEncoder().encode(text);
  function pack(events) {
    const body = encode(JSON.stringify(events));
    const length = new Uint8Array(8);
    new DataView(length.buffer).setBigUint64(0, BigInt(body.length));
    return new Uint8Array([
      ...encode("harw.frontend.required\0\x01"), ...new Uint8Array(80).fill(1), 1,
      ...encode("harw.frontend\0\x01\x02"), ...new Uint8Array(64).fill(2), ...length, ...body
    ]);
  }
  let approved, result, granted = true;
  const render = requiredRenderer(mock, {
    currentApprovedReactEnvelope() { return approved; },
    commitIfCurrent(bytes, element) {
      if (!granted) return false;
      result = element;
      return true;
    }
  });
  const make = events => {
    approved = pack(events);
    render(approved.slice());
    return result;
  };
  const text = "<b>🧩</b>";
  const p = make([1, ["o","p"], ["t",text], ["c","p"]]);
  if (p.tag !== "p" || p.props !== null || p.children[0] !== text) throw Error("literal");
  function reject(bytes) {
    try { render(bytes); } catch { return; }
    throw Error("unapproved render");
  }
  for (let i = 0; i < approved.length; ++i) {
    const changed = approved.slice();
    changed[i] ^= 1;
    reject(changed);
  }
  reject(approved.subarray(1));
  granted = false;
  reject(approved);
  granted = true;
  for (const events of [
    [2, ["o","p"], ["t","x"], ["c","p"]],
    [1, ["o","script"], ["t","x"], ["c","script"]],
    [1, ["o","p"], ["t","x"], ["c","div"]],
    [1, ["o","p"], ["o","div"], ["t","x"], ["c","div"], ["c","p"]],
    [1, ["o","p"], ["t","ok"], ["c","p"], ["t","outside"]]
  ]) {
    let rejected = false;
    try { make(events); } catch { rejected = true; }
    if (!rejected) throw Error("expected rejection");
  }
}
