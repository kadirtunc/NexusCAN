/** Remote-agent buses (device id `remote_direct:<host>`): the agent owns the hardware mode (read-only here); the desktop only Arms/Disarms software TX. */
export function isRemoteDirectBus(deviceId: string | null | undefined): boolean {
  return typeof deviceId === 'string' && deviceId.startsWith('remote_direct:');
}

/** Why Arm is unavailable on a remote bus, or `null` when allowed by both agent permissions. */
export function remoteArmBlock(
  hwAllowTx: boolean | null | undefined,
  txAllowed: boolean | null | undefined,
): 'hw' | 'sw' | null {
  if (hwAllowTx !== true) return 'hw';
  if (txAllowed !== true) return 'sw';
  return null;
}
