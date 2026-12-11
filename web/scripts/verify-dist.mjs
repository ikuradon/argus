// Independent check of web/dist (also run by `just web-check`): digests, lengths, round-trip decoding.
import { verifyDist } from './dist-format.mjs';

const dist = new URL('../dist/', import.meta.url).pathname;
const problems = verifyDist(dist);
if (problems.length) {
  process.stderr.write(`dist verification failed:\n${problems.map((p) => ` - ${p}`).join('\n')}\n`);
  process.exit(1);
}
process.stdout.write('dist verification passed (digests, lengths and br/gz round-trips)\n');
