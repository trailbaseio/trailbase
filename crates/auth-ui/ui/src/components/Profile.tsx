import { createResource, createSignal, Switch, Show, Match } from "solid-js";
import type { Signal } from "solid-js";
import {
  TbFillUser,
  TbOutlineEdit,
  TbOutlineLink,
  TbOutlineLinkOff,
  TbOutlineLogout,
  TbOutlineMailShare,
  TbOutlineMenu2,
  TbOutlinePassword,
  TbOutlineTrash,
  TbOutlineUser,
} from "solid-icons/tb";
import { useStore } from "@nanostores/solid";
import type { Client, User } from "trailbase";

import { HOST, AVATAR_API, AUTH_API } from "@/lib/constants";
import { $client } from "@/lib/client";
import { cn } from "@/lib/utils";
import { levelToStyle, type Level } from "@/lib/alert";

import { Button, buttonVariants } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { showToast } from "@/components/ui/toast";
import { ErrorBoundary } from "@/components/ErrorBoundary";
import { TotpToggleButton } from "@/components/Totp";
import { LinkOAuthDialog } from "@/components/LinkOAuth";
import { SwitchThemeButton } from "@/components/ThemeSwitcher";
import {
  Dialog,
  DialogContent,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";

import type { ConfiguredOAuthProvidersResponse } from "../../../../assets/js/bindings/dist";

function avatarUrl(user: User): string {
  return `${AVATAR_API}/${user.id}`;
}

function DeleteAccountDialog(props: { client: Client; open: Signal<boolean> }) {
  // eslint-disable-next-line
  const [open, setOpen] = props.open;

  return (
    <Dialog id="delete-account" open={open()} onOpenChange={setOpen}>
      <DialogContent>
        <DialogHeader>
          <DialogTitle>Delete Account</DialogTitle>
        </DialogHeader>
        Are you sure you want to proceed? The deletion is destructive and cannot
        be reverted.
        <DialogFooter>
          <Button variant="outline" onClick={() => setOpen(false)}>
            Back
          </Button>

          <Button
            variant="destructive"
            onClick={() => {
              (async () => {
                try {
                  await props.client.deleteUser();
                  window.location.replace("/_/auth/login");
                } catch (err) {
                  showToast({
                    title: "User deletion",
                    description: `${err}`,
                    variant: "error",
                  });
                } finally {
                  setOpen(false);
                }
              })();
            }}
          >
            Delete
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

function Avatar(props: { client: Client; user: User }) {
  const [failed, setFailed] = createSignal(false);

  let fileRef: HTMLInputElement | undefined;
  let formRef: HTMLFormElement | undefined;

  return (
    <form
      ref={formRef}
      method="dialog"
      enctype="multipart/form-data"
      class="flex items-center justify-between"
      onSubmit={async (ev: SubmitEvent) => {
        ev.preventDefault();

        const form = ev.currentTarget;
        if (form) {
          const formData = new FormData(form as HTMLFormElement);
          const response = await props.client.fetch(AVATAR_API, {
            method: "POST",
            body: formData,
          });

          if (response.ok) {
            window.location.reload();
          }
        }
      }}
    >
      <input
        hidden
        ref={fileRef}
        type="file"
        name="file"
        required
        accept="image/png, image/jpeg"
        onChange={(_e: Event) => {
          formRef!.requestSubmit();
        }}
      />

      <div class="relative">
        <button
          class="bg-muted rounded-sm p-2 hover:bg-gray-200"
          onClick={() => fileRef!.click()}
        >
          <object
            class="rounded-sm"
            type="image/jpeg"
            data={avatarUrl(props.user)}
            width={60}
            height={60}
            aria-label="Avatar image"
            onError={() => {
              setFailed(true);
            }}
          >
            {/* Fallback */}
            <TbFillUser size={60} color="#0073aa" />
          </object>

          <div class="absolute right-1 bottom-1">
            <TbOutlineEdit />
          </div>
        </button>

        <Show when={!failed()}>
          <div class="absolute top-1 right-1">
            <button
              class={cn(DESTRUCTIVE_ICON_STYLE, "rounded-full bg-white/75")}
              onClick={async () => {
                const response = await props.client.fetch(AVATAR_API, {
                  method: "DELETE",
                });
                if (response.ok) {
                  window.location.reload();
                }
              }}
            >
              <TbOutlineTrash />
            </button>
          </div>
        </Show>
      </div>
    </form>
  );
}

function ProfileTable(props: { client: Client; user: User }) {
  const alert = () => new URL(location.href).searchParams.get("alert");
  const [deleteAccountOpen, setDeleteAccountOpen] = createSignal(false);
  const [linkOauthOpen, setLinkOAuthOpen] = createSignal(false);
  const isOAuth = () => (props.user.provider ?? 0) > 0;
  const [oauthProviders] = createResource(async () => {
    const resp = await fetch(`${AUTH_API}/oauth/providers`);
    return (await resp.json()) as ConfiguredOAuthProvidersResponse;
  });

  const hasOAuthProviders = () => {
    const providers = oauthProviders();
    return providers !== undefined ? providers.providers.length > 0 : false;
  };

  return (
    <>
      <Card class="w-[80dvw] max-w-[540px] p-8">
        <div class="flex items-center justify-between">
          <h1>User Profile</h1>

          <div class="flex items-center gap-2">
            <SwitchThemeButton />

            <a class={cn(ICON_STYLE)} href={`${HOST}/_/auth/logout`}>
              <TbOutlineLogout />
            </a>

            <DropdownMenu>
              <DropdownMenuTrigger class={cn(ICON_STYLE, "size-[32px]")}>
                <TbOutlineMenu2 />
              </DropdownMenuTrigger>

              <DropdownMenuContent>
                <a href="/_/auth/change_email">
                  <DropdownMenuItem>
                    <TbOutlineMailShare />
                    Change Email
                  </DropdownMenuItem>
                </a>

                <Show when={props.user.username !== null}>
                  <a href="/_/auth/change_username">
                    <DropdownMenuItem>
                      <TbOutlineUser />
                      Change Username
                    </DropdownMenuItem>
                  </a>
                </Show>

                <Show when={!isOAuth()}>
                  <a href="/_/auth/change_password">
                    <DropdownMenuItem>
                      <TbOutlinePassword />
                      Change Password
                    </DropdownMenuItem>
                  </a>
                </Show>

                <Show when={!isOAuth() && hasOAuthProviders()}>
                  <DropdownMenuItem onClick={() => setLinkOAuthOpen(true)}>
                    <TbOutlineLink />
                    Link OAuth
                  </DropdownMenuItem>
                </Show>

                <Show when={isOAuth() && props.user.email !== ""}>
                  <a
                    onClick={() => {
                      (async () => {
                        const resp = await fetch(
                          `${AUTH_API}/oauth/unlink/request`,
                          {
                            method: "POST",
                          },
                        );

                        if (resp.status < 400) {
                          showToast({
                            title: "Unlink Email sent",
                            variant: "success",
                          });
                        }

                        const err = await resp.text();
                        showToast({
                          title: "Failed to unlink",
                          description: `${err}`,
                          variant: "error",
                        });
                      })();
                    }}
                  >
                    <DropdownMenuItem>
                      <TbOutlineLinkOff />
                      Unlink OAuth
                    </DropdownMenuItem>
                  </a>
                </Show>

                <DropdownMenuSeparator />

                <DropdownMenuItem
                  class="data-[highlighted]:bg-destructive"
                  onClick={() => setDeleteAccountOpen((old) => !old)}
                >
                  <TbOutlineTrash /> Delete Account
                </DropdownMenuItem>

                <DropdownMenuSeparator />

                <a href={`${HOST}/_/auth/logout`}>
                  <DropdownMenuItem>
                    <TbOutlineLogout /> Logout
                  </DropdownMenuItem>
                </a>

                <Show when={import.meta.env.DEV}>
                  <DropdownMenuSeparator />
                  <DropdownMenuItem
                    onClick={() => {
                      throw Error("Exception");
                    }}
                  >
                    Throw (DEV)
                  </DropdownMenuItem>
                </Show>
              </DropdownMenuContent>
            </DropdownMenu>

            <DeleteAccountDialog
              client={props.client}
              open={[deleteAccountOpen, setDeleteAccountOpen]}
            />

            <LinkOAuthDialog
              client={props.client}
              open={[linkOauthOpen, setLinkOAuthOpen]}
              providers={oauthProviders()?.providers ?? []}
            />
          </div>
        </div>

        <div class="my-4 flex w-full items-center gap-4">
          <Avatar client={props.client} user={props.user} />

          <div class="flex flex-col gap-2">
            <Show when={props.user.username !== null}>
              <div>
                Username: <strong>{props.user.username}</strong>
              </div>
            </Show>

            <Show when={props.user.email !== null}>
              <div>
                Email: <strong>{props.user.email}</strong>
              </div>
            </Show>

            <Show when={import.meta.env.DEV}>
              <div>Id: {props.user.id}</div>
            </Show>
          </div>
        </div>

        <div class="my-4 flex w-full flex-col items-end gap-2">
          <Show when={!isOAuth()}>
            <TotpToggleButton {...props} />
          </Show>
        </div>
      </Card>

      <Show when={alert()}>
        <AlertBox message={alert()!} level="info" />
      </Show>
    </>
  );
}

export function Profile() {
  const client = useStore($client);

  return (
    <ErrorBoundary>
      <Switch fallback={<div>Something went wrong</div>}>
        <Match when={client() === undefined}>
          <div>Loading...</div>
        </Match>

        <Match when={client()?.user() === undefined}>
          {/* NOTE: We're double redirecting via logout. This is more robust in case there are some lingering invalid cookies */}
          <a
            class={buttonVariants({ variant: "default" })}
            href="/_/auth/logout"
          >
            Login
          </a>
        </Match>

        <Match when={client()?.user()}>
          <ProfileTable client={client()!} user={client()!.user()!} />
        </Match>
      </Switch>
    </ErrorBoundary>
  );
}

function AlertBox(props: { message: string; level: Level }) {
  return (
    <div
      id="alert-box"
      class={cn("m-4 rounded-xl p-4 outline-1", levelToStyle(props.level))}
    >
      {props.message}
    </div>
  );
}

const ICON_STYLE = [
  "inline-flex",
  "items-center",
  "justify-center",
  "rounded-md",
  "p-2",
  "hover:text-primary-foreground",
  "hover:bg-primary/90",
  "data-[expanded]:text-primary-foreground",
  "data-[expanded]:bg-primary/90",
];

const DESTRUCTIVE_ICON_STYLE = [
  "inline-flex",
  "items-center",
  "justify-center",
  "rounded-md",
  "p-2",
  "hover:text-primary-foreground",
  "hover:bg-destructive/90",
];
