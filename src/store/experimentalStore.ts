/// <reference types="vite/client" />

/**
 * Opt in to NexusCloud for every browser served by this Vite development instance.
 */
const CLOUD_ENABLED = import.meta.env.DEV && import.meta.env.VITE_NEXUS_CLOUD === '1';

export function isExperimentalCloudEnabled(): boolean {
  return CLOUD_ENABLED;
}

export { isExperimentalCloudEnabled as useExperimentalCloud };
