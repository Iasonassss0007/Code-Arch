import type { Shared } from "./types";
import { ping } from "./b";
export const runA = (s: Shared) => ping(s.id);
