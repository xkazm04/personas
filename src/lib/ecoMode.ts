/** Injected before the first module by the desktop launch profile. */
export function isEcoMode(): boolean {
  return Reflect.get(globalThis, '__PERSONAS_ECO__') === true;
}
