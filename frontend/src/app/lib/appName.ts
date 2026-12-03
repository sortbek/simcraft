'use client';

import { useEffect, useState } from 'react';
import { apiUrl, fetchJsonOr } from './api';

export const PRODUCT_NAME = 'SimHammer';

let pending: Promise<string | null> | null = null;

/** A self-hosted server's `APP_NAME`, or null for plain SimHammer. Fetched once. */
function fetchCustomName(): Promise<string | null> {
  pending ??= fetchJsonOr<{ app_name?: string }>(apiUrl('/api/config'), {}).then(
    (c) => c.app_name?.trim() || null
  );
  return pending;
}

/** The name the UI shows; `custom` when the server renamed it. */
export function useAppName(): { name: string; custom: boolean } {
  const [custom, setCustom] = useState<string | null>(null);
  useEffect(() => {
    let live = true;
    fetchCustomName().then((n) => live && setCustom(n));
    return () => {
      live = false;
    };
  }, []);
  return { name: custom ?? PRODUCT_NAME, custom: custom !== null };
}
