import fs from "node:fs";

const path = process.argv[2];
const expected = 256 * 1024;
const buf = fs.readFileSync(path);
let bad = -1;
for (let i = 0; i < expected; i++) {
  if (buf[i] !== i % 251) {
    bad = i;
    break;
  }
}
console.log(`size=${buf.length} expected=${expected} first_mismatch=${bad}`);
process.exit(buf.length === expected && bad === -1 ? 0 : 1);
