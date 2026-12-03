import { expect, test, inject } from "vitest";
import type { LinkOAuthRequest } from "trailbase-bindings";

import { serverAddress, serverPort } from "../util";
import { Client, initClient, exportedForTesting } from "../../src/client";
import type { Tokens } from "../../src/client";

const { checkAuthStatus } = exportedForTesting!;

// Skip oauth/OIDC test for tests against external TB instances, because the
// server's OIDC provider config, needs to match the test setup.
test.skipIf(serverPort() === 4000)("OIDC", async () => {
  const address = inject("oauthServerAddress");
  const providerName = "oidc0";

  const redirectUri = "/_/auth/expected";
  const login = await fetch(
    `http://${serverAddress()}/api/auth/v1/oauth/${providerName}/login?redirect_uri=${redirectUri}`,
    {
      redirect: "manual",
    },
  );

  expect(login.status).toBe(303);
  const location = login.headers.get("location")!;
  expect(location).toContain(`http://localhost:${address.port}/authorize`);

  // NOTE: The fake OAuth provider uses a 302, we use 303 which has more consistent semantics across browsers.
  const authorize = await fetch(location, { redirect: "manual" });
  expect(authorize.status).toBe(302);

  // The redirect by the Auth-UI is constructed using the `config.server.site_url`,
  // which is set to `localhost.trailbase.io:4000`. Unless we want to change the
  // config for each test setup, we're rewriting the address here.
  const callbackUrl = authorize.headers.get("location")!;
  const expected = "http://localhost.trailbase.io:4000";
  expect(callbackUrl).contains(expected);

  const callback = await fetch(
    callbackUrl.replace(expected, `http://${serverAddress()}`),
    {
      redirect: "manual",
      credentials: "include",
      headers: {
        // Forward "auth_stat" cookie.
        cookie: login.headers.getSetCookie()[0],
      },
    },
  );

  expect(callback.status).toBe(303);
  expect(callback.headers.get("location")).toBe(redirectUri);
  const newCookies = extractSetCookies(callback);

  // Make sure we're un-setting the ephemeral state cookie.
  expect(newCookies["auth_state"]).toBeUndefined();

  const authToken = newCookies["auth_token"];
  expect(authToken).to.be.a("string").and.match(/^ey.*/);

  const refreshToken = newCookies["refresh_token"];
  expect(refreshToken).to.be.a("string").and.to.not.equal("");

  const client = initClient(new URL(`http://${serverAddress()}`), {
    tokens: {
      auth_token: authToken as string,
      refresh_token: refreshToken as string,
      csrf_token: null,
    } satisfies Tokens,
  });

  expect(await checkAuthStatus(client)).not.toBeUndefined();

  // provided by OAuthServer
  const expectedEmail = "joana@doe.org";
  expect(client.user()?.email).toBe(expectedEmail);

  const password = "secret!1!!";
  const _ = password;

  try {
    // TODO WIP: We're turning unlinking into a two-step process via email token.
    //
    // await unlinkOAuth(client, {
    //   new_password: password,
    //   new_password_repeat: password,
    //   redirect_uri: null,
    //   err_redirect_uri: null,
    // });
    //
    // await client.logout();
    // expect(client.tokens()).toBeUndefined();
    // await client.login(expectedEmail, password);
    // expect(await checkAuthStatus(client)).not.toBeUndefined();

    // TODO WIP: relinking requires unlinking first.
    //
    // Triggers redirect to external OAuth provider.
    // const linkResp = await startLinkingOAuth(client, {
    //   provider: providerName,
    //   old_password: password,
    //   redirect_uri: null,
    //   err_redirect_uri: null,
    // });
    //
    // expect(linkResp.status).toBe(303);
    // const location = linkResp.headers.get("location")!;
    // expect(location).toContain(`http://localhost:${address.port}/authorize`);
    //
    // const authorize = await fetch(location, { redirect: "manual" });
    // expect(authorize.status).toBe(302);
    //
    // const callbackUrl = authorize.headers.get("location")!;
    // expect(callbackUrl).contains(expected);
    //
    // const callback = await fetch(
    //   callbackUrl.replace(expected, `http://${serverAddress()}`),
    //   {
    //     redirect: "manual",
    //     credentials: "include",
    //     headers: {
    //       // Forward "auth_stat" cookie.
    //       cookie: linkResp.headers.getSetCookie()[0],
    //     },
    //   },
    // );
    //
    // expect(callback.status, await callback.text()).toBe(200);
    // // expect(callback.status, await callback.text()).toBe(303);
    // // expect(callback.headers.get("location")).toBe(redirectUri);
    // const newCookies = extractSetCookies(callback);
    //
    // // Make sure we're un-setting the ephemeral state cookie.
    // expect(newCookies["auth_state"]).toBeUndefined();
    //
    // const authToken = newCookies["auth_token"];
    // expect(authToken).to.be.a("string").and.match(/^ey.*/);
    //
    // const refreshToken = newCookies["refresh_token"];
    // expect(refreshToken).to.be.a("string").and.to.not.equal("");
  } finally {
    // Make sure the next time the test runs, the user is wiped and logging in
    // via OAuth creates the user anew. Otherwise, a straggling unlinked user
    // may prevent OAuth-login on next execution.
    await client.deleteUser();
  }
});

// NOTE: this doesn't complete linking, it merely kicks it off and a redirect to the OAuth provider is needed.
async function _startLinkingOAuth(
  client: Client,
  req: LinkOAuthRequest,
): Promise<Response> {
  return await client.fetch(`${authApiBasePath}/oauth/link`, {
    method: "POST",
    body: JSON.stringify(req),
    redirect: "manual",
    throwOnError: false,
  });
}

// async function unlinkOAuth(
//   client: Client,
//   req: UnlinkOAuthRequest,
// ): Promise<void> {
//   await client.fetch(`${authApiBasePath}/oauth/unlink`, {
//     method: "POST",
//     body: JSON.stringify(req),
//   });
// }

interface Cookie {
  name: string;
  value: string;
}

function extractSetCookies(resp: Response): Record<string, string | undefined> {
  return Object.fromEntries(
    resp.headers
      .getSetCookie()
      .map((s) => {
        const c = parseCookie(s);
        return c !== null ? [c.name, c.value] : null;
      })
      .filter((e) => e !== null),
  );
}

function parseCookie(header: string): Cookie | null {
  // Only the first ';'-segment is the name=value pair
  const nameValuePair = header.split(";", 1)[0];

  // Split the first '=' only.
  const eq = nameValuePair.indexOf("=");
  if (eq === -1) {
    return null;
  }

  const name = nameValuePair.slice(0, eq).trim();
  const value = nameValuePair.slice(eq + 1).trim();

  if (name === "") {
    return null;
  }

  return { name, value };
}

const authApiBasePath = "/api/auth/v1";
