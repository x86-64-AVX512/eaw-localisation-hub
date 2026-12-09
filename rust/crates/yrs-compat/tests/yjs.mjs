import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { createRequire } from 'node:module';

const require = createRequire(import.meta.url);
assert.equal(
  require('yjs/package.json').version,
  '13.6.27',
  'Install the PoC dependencies with npm ci --prefix rust/crates/yrs-compat',
);

const operation = process.argv[2];
const input = JSON.parse(readFileSync(0, 'utf8'));
let now = 1000;
// lib0 captures Date.now at import. Use the same timestamps as the Rust undo test.
if (operation === 'undo') Date.now = () => now;
const Y = await import('yjs');

function document(clientID) {
  const doc = new Y.Doc();
  doc.clientID = clientID;
  return { doc, text: doc.getText('content') };
}

function seed() {
  const fixture = document(17);
  fixture.text.insert(0, 'А😀中éЯ');
  return fixture;
}

const encode = (position) => [...Y.encodeRelativePosition(position)];
const decode = (wire) => Y.decodeRelativePosition(Uint8Array.from(wire));
const apply = (doc, update) => Y.applyUpdate(doc, Uint8Array.from(update), 'remote');
const updateSince = (doc, before) => [...Y.encodeStateAsUpdate(doc, before)];

function offsets(doc, text, anchors) {
  return anchors.map((anchor) => {
    const position = Y.createAbsolutePositionFromRelativePosition(anchor, doc);
    assert.equal(position.type, text);
    return [position.index, position.assoc];
  });
}

const operations = {
  seed() {
    const { doc, text } = seed();
    return {
      update: updateSince(doc),
      anchors: [0, 2, 3, 5, 6].flatMap((index) =>
        [-1, 0].map((assoc) => encode(Y.createRelativePositionFromTypeIndex(text, index, assoc))),
      ),
    };
  },
  edit() {
    const { doc, text } = seed();
    apply(doc, input.update);
    const before = text.toString();
    const state = Y.encodeStateVector(doc);
    doc.transact(() => {
      text.delete(0, 1);
      text.insert(2, '漢🙂');
    });
    return { before, text: text.toString(), update: updateSince(doc, state) };
  },
  split() {
    const { doc, text } = seed();
    apply(doc, input);
    const before = text.toString();
    const state = Y.encodeStateVector(doc);
    text.delete(3, 1);
    return { before, update: updateSince(doc, state) };
  },
  anchors() {
    const { doc, text } = seed();
    apply(doc, input.update);
    const state = Y.encodeStateVector(doc);
    doc.transact(() => {
      text.insert(0, 'Є');
      text.delete(text.toString().indexOf('é'), 1);
      text.insert(text.length, '終');
    });
    const rust = input.rustAnchors.map(decode);
    return {
      update: updateSince(doc, state),
      yjsOffsets: offsets(doc, text, input.yjsRoundTrip.map(decode)),
      rustOffsets: offsets(doc, text, rust),
      rustRoundTrip: rust.map(encode),
    };
  },
  remote() {
    const { doc, text } = document(17);
    return ['^', 'R', 'S'].map((piece) => {
      const state = Y.encodeStateVector(doc);
      text.insert(text.length, piece);
      return updateSince(doc, state);
    });
  },
  undo() {
    const { doc, text } = document(21);
    const local = {};
    const undo = new Y.UndoManager(text, { trackedOrigins: new Set([local]), captureTimeout: 500 });
    apply(doc, input[0]);
    doc.transact(() => text.insert(0, 'a'), local);
    now = 1200;
    apply(doc, input[1]);
    now = 1300;
    doc.transact(() => text.insert(0, 'b'), local);
    now = 1799;
    apply(doc, input[2]);
    now = 1800;
    doc.transact(() => text.insert(0, 'c'), local);
    assert.equal(undo.undoStack.length, 2);
    const trace = [text.toString()];
    for (const action of ['undo', 'undo', 'redo', 'redo']) {
      assert.ok(undo[action]());
      trace.push(text.toString());
    }
    assert.equal(undo.redo(), null);
    return trace;
  },
};

process.stdout.write(JSON.stringify(operations[operation]()));
