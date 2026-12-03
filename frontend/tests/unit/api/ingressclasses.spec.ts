import { describe, expect, it } from "vitest";
import { ingressclassesApi } from "@/api/ingressclasses";
import { mockFetchOnce } from "../helpers/mockFetch";

describe("ingressclassesApi", () => {
  // GET /api/ingressclasses as the backend serializes it
  // (`IngressClassListResponse` in src/handlers/ingressclasses.rs, whose
  // tests check the same `ingress_classes` field). The deployment page used
  // to read `classes` through a second client typed that way, so its Add
  // ingress dialog never opened (#352).
  const body = {
    ingress_classes: [
      { name: "alb", controller: "ingress.k8s.aws/alb", is_default: true, parameters: null },
      { name: "nginx", controller: "k8s.io/ingress-nginx", is_default: false, parameters: null },
    ],
  };

  it("list() returns the classes under ingress_classes", async () => {
    const fetchMock = mockFetchOnce({ body });
    const res = await ingressclassesApi.list();
    expect(fetchMock.mock.calls[0][0]).toBe("/api/ingressclasses");
    expect(res.ingress_classes.map((c) => c.name)).toEqual(["alb", "nginx"]);
    expect(res.ingress_classes.find((c) => c.is_default)?.name).toBe("alb");
  });
});
