import { runA } from "./a";
export const ping = (id: string) => (id ? id : runA({ id: "x" }));
