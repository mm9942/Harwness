// Source-only fixture for the existing browser test owner.
import {elementFromV1} from "./react.mjs";
export function checkFrontendAdapter() {
  const mock = { createElement: (tag, props, ...children) => ({tag, props, children}) };
  const make = events => elementFromV1(mock, new TextEncoder().encode(JSON.stringify(events)));
  const text = "<b>🧩</b>";
  const p = make([1, ["o","p"], ["t",text], ["c","p"]]);
  if (p.tag !== "p" || p.props !== null || p.children[0] !== text) throw Error("literal");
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
