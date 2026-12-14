/**
 * Vault domain store -- credentials, databases, rotation, catalog UI prefs.
 */
import { create } from "zustand";
import { createCoreState, type VaultStore } from "./storeTypes";

import { createCredentialSlice } from "./slices/vault/credentialSlice";
import { createDatabaseSlice } from "./slices/vault/databaseSlice";
import { createRotationSlice } from "./slices/vault/rotationSlice";
import { createCatalogPrefsSlice } from "./slices/vault/catalogPrefsSlice";

export const useVaultStore = create<VaultStore>()((...a) => ({
  ...createCoreState(),
  ...createCredentialSlice(...a),
  ...createDatabaseSlice(...a),
  ...createRotationSlice(...a),
  ...createCatalogPrefsSlice(...a),
}));
