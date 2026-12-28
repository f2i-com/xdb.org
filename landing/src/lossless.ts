// XDB answers in JSON. JSON.parse turns 9007199254740993 into ...992 and makes
// 2.0 and 2 the same, so where that matters the numbers are kept as written.

const pattern = /"(?:[^"\\]|\\.)*"|-?\d+(?:\.\d+)?(?:[eE][+-]?\d+)?/g

/** Parses JSON with every number as `{ n: "its digits" }`. */
export const parseLossless = (json: string): unknown =>
  JSON.parse(json.replace(pattern, (token) => (token[0] === '"' ? token : `{"n":"${token}"}`)))

export const isInteger = (digits: string) => /^-?\d+$/.test(digits)
