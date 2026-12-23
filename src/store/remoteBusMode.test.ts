/** Dependency-free checks for remote bus helpers. Run: `npm run test:remotemode`. */
import { isRemoteDirectBus, remoteArmBlock } from './remoteBusMode';

function eq(got: unknown, want: unknown): void {
  if (JSON.stringify(got) !== JSON.stringify(want)) {
    throw new Error(`remoteBusMode: got ${JSON.stringify(got)} want ${JSON.stringify(want)}`);
  }
}

eq(isRemoteDirectBus('remote_direct:bbb.local:8080'), true);
eq(isRemoteDirectBus('socketcan:can0'), false);
eq(isRemoteDirectBus(undefined), false);
eq(remoteArmBlock(false, false), 'hw');
eq(remoteArmBlock(true, false), 'sw');
eq(remoteArmBlock(true, true), null);
eq(remoteArmBlock(null, undefined), 'hw');
console.log('remoteBusMode: 7 passed');
