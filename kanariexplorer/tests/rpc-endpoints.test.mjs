import { describe, expect, test } from "bun:test";
import { deriveAuthorityRpcEndpoints } from "../app/lib/rpc.ts";

const networkStatus = {
  local_authority_id: "0x1",
  authority_count: 2,
  authorities: [
    { authority_id: "0x0001", local: true },
    { authority_id: "0x2", local: false },
  ],
};

describe("deriveAuthorityRpcEndpoints", () => {
  test("uses configured URLs matched by normalized authority ID", () => {
    const endpoints = deriveAuthorityRpcEndpoints(
      "https://rpc-devnet.example.com",
      networkStatus,
      [
        { name: "0x1", url: "https://node1.example.com" },
        { name: "0X2", url: "https://node2.example.com" },
      ],
    );

    expect(endpoints.map((endpoint) => endpoint.url)).toEqual([
      "https://node1.example.com",
      "https://node2.example.com",
    ]);
  });

  test("keeps port-increment behavior for unmapped authorities", () => {
    const endpoints = deriveAuthorityRpcEndpoints(
      "https://rpc-devnet.example.com",
      networkStatus,
      [],
    );

    expect(endpoints.map((endpoint) => endpoint.url)).toEqual([
      "https://rpc-devnet.example.com",
      "https://rpc-devnet.example.com:453",
    ]);
  });
});
