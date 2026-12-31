import { createSignal, createEffect, on } from "solid-js";
import type { Signal } from "solid-js";
import type { Client } from "trailbase";
import type { LinkOAuthRequest } from "trailbase-bindings";

import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Label } from "@/components/ui/label";
import { showToast } from "@/components/ui/toast";
import { TextField, TextFieldInput } from "@/components/ui/text-field";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";

import { AUTH_API } from "@/lib/constants";

export function LinkOAuthDialog(props: {
  client: Client;
  providers: [string, string][];
  open: Signal<boolean>;
}) {
  // eslint-disable-next-line
  const [open, setOpen] = props.open;
  const [provider, setProvider] = createSignal<[string, string] | null>(
    props.providers[0],
  );

  // explicitly track.
  createEffect(
    on(
      () => props.providers,
      (next) => {
        setProvider(next[0]);
      },
    ),
  );

  let oldPassword: HTMLInputElement | undefined;

  async function onSubmit(_ev: SubmitEvent) {
    try {
      const p = provider();
      if (!p) {
        throw Error(`no provider selected`);
      }

      // This would trigger a redirect. Make it manual instead and navigate
      // subsequently to avoid access-control policy violation.
      const resp = await props.client.fetch(`${AUTH_API}/oauth/link`, {
        method: "POST",
        throwOnError: true,
        redirect: "manual",
        body: JSON.stringify({
          provider: p[0],
          old_password: oldPassword?.value ?? "",
          redirect_uri: null,
          err_redirect_uri: null,
        } satisfies LinkOAuthRequest),
      });

      const authorizeUrl = resp.headers.get("location");
      if (resp.status !== 303 || !authorizeUrl) {
        throw Error("missing OAuth authorize redirect");
      }

      const targetUrl = new URL(authorizeUrl);
      window.location.assign(targetUrl.href);
    } catch (err) {
      showToast({
        title: "Error linking OAuth",
        description: `${err}`,
        variant: "error",
      });
    }
  }

  return (
    <Dialog id="link-dialog" open={open()} onOpenChange={setOpen}>
      <DialogContent class="sm:max-w-[500px]">
        <form
          method="dialog"
          onSubmit={onSubmit}
          class="flex flex-col gap-4 py-2"
        >
          <DialogHeader>
            <DialogTitle>Link OAuth Account</DialogTitle>
          </DialogHeader>

          <div
            class="grid grid-cols-2 items-center gap-4"
            style={{ "grid-template-columns": "auto 1fr" }}
          >
            <Label>Password</Label>
            <TextField>
              <TextFieldInput
                required={true}
                name="old_password"
                type="text"
                autocomplete="off"
                ref={oldPassword}
              />
            </TextField>

            <Label>Provider</Label>
            <Select<[string, string]>
              required={true}
              multiple={false}
              name="provider"
              options={props.providers}
              value={provider()}
              optionValue={(e) => e[0]}
              onChange={setProvider}
              itemComponent={(props) => {
                const [_id, displayName] = props.item.rawValue;
                return <SelectItem item={props.item}>{displayName}</SelectItem>;
              }}
            >
              <SelectTrigger aria-label="Mode">
                <SelectValue<[string, string]>>
                  {(state) => {
                    const [_id, displayName] = state.selectedOption();
                    return displayName;
                  }}
                </SelectValue>
              </SelectTrigger>

              <SelectContent />
            </Select>

            <DialogFooter>
              <Button type="submit">Confirm</Button>
            </DialogFooter>
          </div>
        </form>
      </DialogContent>
    </Dialog>
  );
}
