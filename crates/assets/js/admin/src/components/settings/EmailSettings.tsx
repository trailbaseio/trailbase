import { createSignal, For, Switch, Match } from "solid-js";
import { createForm } from "@tanstack/solid-form";
import { useQueryClient } from "@tanstack/solid-query";
import { useStore } from "@nanostores/solid";

import {
  Accordion,
  AccordionContent,
  AccordionItem,
  AccordionTrigger,
} from "@/components/ui/accordion";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardHeader } from "@/components/ui/card";
import {
  Dialog,
  DialogContent,
  DialogTitle,
  DialogFooter,
} from "@/components/ui/dialog";
import { Label } from "@/components/ui/label";
import { showToast } from "@/components/ui/toast";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import {
  TextField,
  TextFieldLabel,
  TextFieldInput,
} from "@/components/ui/text-field";
import type { CommonProps } from "@/components/settings/SettingsPage";

import {
  unsetOrLargerThanZero,
  unsetOrNotEmptyValidator,
  buildOptionalTextAreaFormField,
  buildOptionalSmallIntegerFormField,
  buildOptionalTextFormField,
} from "@/components/FormFields";
import type { FormApiT } from "@/components/FormFields";

import type { TestEmailRequest } from "trailbase-bindings";

import {
  Config,
  EmailConfig,
  SmtpEncryption,
  smtpEncryptionToJSON,
} from "@proto/config";
import { createConfigQuery, setConfig } from "@/lib/api/config";
import { $user } from "@/lib/client";
import { adminFetch } from "@/lib/fetch";

import DEFAULT_EMAIL_VERIFICATION_SUBJECT from "@templates/default_email_verification_subject.txt?raw";
import DEFAULT_EMAIL_VERIFICATION_BODY from "@templates/default_email_verification_body.html?raw";

import DEFAULT_EMAIL_CHANGE_ADDRESS_BODY from "@templates/default_email_change_address_body.html?inline?raw";
import DEFAULT_EMAIL_CHANGE_ADDRESS_SUBJECT from "@templates/default_email_change_address_subject.txt?inline?raw";

import DEFAULT_EMAIL_RESET_PASSWORD_SUBJECT from "@templates/default_email_reset_password_subject.txt?raw";
import DEFAULT_EMAIL_RESET_PASSWORD_BODY from "@templates/default_email_reset_password_body.html?raw";

import DEFAULT_EMAIL_OTP_SUBJECT from "@templates/default_email_otp_subject.txt?raw";
import DEFAULT_EMAIL_OTP_BODY from "@templates/default_email_otp_body.html?raw";

import DEFAULT_EMAIL_OAUTH_UNLINK_SUBJECT from "@templates/default_email_oauth_unlink_subject.txt?raw";
import DEFAULT_EMAIL_OAUTH_UNLINK_BODY from "@templates/default_email_oauth_unlink_body.html?raw";

function EmailTemplate(props: {
  form: FormApiT<EmailConfig>;
  fieldName: string;
  subjectPlaceholder?: string;
  bodyPlaceholder?: string;
  availableTemplateParams: string[];
}) {
  const Parameter = (props: { label: string }) => (
    <>
      {" "}
      <span class="rounded-sm bg-gray-200 font-mono text-nowrap">
        {`{{ ${props.label} }}`}
      </span>{" "}
    </>
  );

  return (
    <div class="my-2 mr-1 flex flex-col gap-4">
      <props.form.Field
        name={`${props.fieldName}.subject`}
        validators={unsetOrNotEmptyValidator()}
      >
        {buildOptionalTextFormField({
          label: textLabel("Subject"),
          placeholder: props.subjectPlaceholder,
          info: (
            <p>
              Valid parameters: <Parameter label="APP_NAME" />
              and
              <Parameter label="EMAIL" />.
            </p>
          ),
        })}
      </props.form.Field>

      <props.form.Field
        name={`${props.fieldName}.body`}
        validators={unsetOrNotEmptyValidator()}
      >
        {buildOptionalTextAreaFormField({
          label: textLabel("Body"),
          placeholder: props.bodyPlaceholder,
          info: (
            <p>
              Valid parameters:
              <For each={props.availableTemplateParams}>
                {(label, index) => (
                  <Switch>
                    <Match when={index() === 0}>
                      <Parameter label={label} />
                    </Match>

                    <Match
                      when={index() >= props.availableTemplateParams.length - 1}
                    >
                      and <Parameter label={label} />
                    </Match>

                    <Match when={true}>
                      , <Parameter label={label} />
                    </Match>
                  </Switch>
                )}
              </For>
            </p>
          ),
          rows: 10,
        })}
      </props.form.Field>
    </div>
  );
}

export function EmailSettings(props: CommonProps) {
  const queryClient = useQueryClient();
  const config = createConfigQuery();

  const [dialogOpen, setDialogOpen] = createSignal(false);

  const Form = (p: { config: EmailConfig }) => {
    const form = createForm(() => ({
      defaultValues: p.config satisfies EmailConfig,
      onSubmit: async ({ value }) => {
        const c = config.data?.config;
        if (!c) {
          console.warn("Missing base config.");
          return;
        }

        const newConfig = Config.fromPartial(c);
        newConfig.email = value;
        await setConfig({
          client: queryClient,
          config: newConfig,
          throw: true,
        });

        props.postSubmit();
      },
    }));

    form.useStore((state) => {
      if (state.isDirty && !state.isSubmitted) {
        props.markDirty();
      }
    });

    return (
      <form
        method="dialog"
        onSubmit={(e: SubmitEvent) => {
          e.preventDefault();
          form.handleSubmit();
        }}
      >
        <div class="flex flex-col gap-4">
          <Card id="smtp">
            <CardHeader>
              <h2>SMTP</h2>
            </CardHeader>

            <CardContent class={flexColStyle}>
              <p class="mb-4 text-sm">
                The SMTP server to be used for email delivery. When no SMTP is
                configured, your local <span class="font-mono">sendmail</span>{" "}
                will be used. Before going to production, please make sure to
                set up a suitable SMTP server. Otherwise, your emails will
                likely get classified as Spam.{" "}
              </p>

              <form.Field
                name="smtpHost"
                validators={unsetOrNotEmptyValidator()}
              >
                {buildOptionalTextFormField({ label: textLabel("Host") })}
              </form.Field>

              <form.Field name="smtpPort" validators={unsetOrLargerThanZero()}>
                {buildOptionalSmallIntegerFormField({
                  label: textLabel("Port"),
                  min: 1,
                  max: 65535,
                  format: false,
                })}
              </form.Field>

              <form.Field name="smtpEncryption">
                {(field) => {
                  return (
                    <TextField class="w-full">
                      <div
                        class="grid items-center gap-x-2 gap-y-1"
                        style={{ "grid-template-columns": "auto 1fr" }}
                      >
                        <div class="w-40">
                          <TextFieldLabel>Encryption</TextFieldLabel>
                        </div>

                        <div class="w-full">
                          <SmtpEncryptionSelect
                            value={field().state.value}
                            handleChange={field().handleChange}
                          />
                        </div>
                      </div>
                    </TextField>
                  );
                }}
              </form.Field>

              <form.Field
                name="smtpUsername"
                validators={unsetOrNotEmptyValidator()}
              >
                {buildOptionalTextFormField({
                  label: textLabel("Username"),
                  autocomplete: "off",
                })}
              </form.Field>

              <form.Field
                name="smtpPassword"
                validators={unsetOrNotEmptyValidator()}
              >
                {
                  // NOTE: we're not using buildSecretFormField here because it doesn't support optional.
                  buildOptionalTextFormField({
                    type: "password",
                    autocomplete: "off",
                    label: textLabel("Password"),
                  })
                }
              </form.Field>
            </CardContent>
          </Card>

          <Card id="sender">
            <CardHeader>
              <h2>Sender</h2>
            </CardHeader>

            <CardContent class={flexColStyle}>
              <form.Field
                name="senderAddress"
                validators={unsetOrNotEmptyValidator()}
              >
                {buildOptionalTextFormField({
                  label: textLabel("Sender Address"),
                  type: "email",
                })}
              </form.Field>

              <form.Field name="senderName">
                {buildOptionalTextFormField({
                  label: textLabel("Sender Name"),
                })}
              </form.Field>
            </CardContent>
          </Card>

          <Card id="templates">
            <CardHeader>
              <h2>Templates</h2>
            </CardHeader>

            <CardContent>
              <Accordion multiple={true} collapsible class="w-full">
                <AccordionItem value="item-email-verification">
                  <AccordionTrigger>Email Verification</AccordionTrigger>

                  <AccordionContent>
                    <EmailTemplate
                      form={form}
                      fieldName="userVerificationTemplate"
                      subjectPlaceholder={DEFAULT_EMAIL_VERIFICATION_SUBJECT}
                      bodyPlaceholder={DEFAULT_EMAIL_VERIFICATION_BODY}
                      availableTemplateParams={[
                        "APP_NAME",
                        "EMAIL",
                        "REDIRECT_URI",
                        "SITE_URL",
                        "TOKEN",
                        "VERIFICATION_URL",
                      ]}
                    />
                  </AccordionContent>
                </AccordionItem>

                <AccordionItem value="item-change-email">
                  <AccordionTrigger>Change Email Address</AccordionTrigger>

                  <AccordionContent>
                    <EmailTemplate
                      form={form}
                      fieldName="changeEmailTemplate"
                      subjectPlaceholder={DEFAULT_EMAIL_CHANGE_ADDRESS_SUBJECT}
                      bodyPlaceholder={DEFAULT_EMAIL_CHANGE_ADDRESS_BODY}
                      availableTemplateParams={[
                        "APP_NAME",
                        "EMAIL",
                        "REDIRECT_URI",
                        "SITE_URL",
                        "TOKEN",
                        "VERIFICATION_URL",
                      ]}
                    />
                  </AccordionContent>
                </AccordionItem>

                <AccordionItem value="item-password-reset">
                  <AccordionTrigger>Password Reset</AccordionTrigger>

                  <AccordionContent>
                    <EmailTemplate
                      form={form}
                      fieldName="passwordResetTemplate"
                      subjectPlaceholder={DEFAULT_EMAIL_RESET_PASSWORD_SUBJECT}
                      bodyPlaceholder={DEFAULT_EMAIL_RESET_PASSWORD_BODY}
                      availableTemplateParams={[
                        "APP_NAME",
                        "EMAIL",
                        "SITE_URL",
                        "TOKEN",
                      ]}
                    />
                  </AccordionContent>
                </AccordionItem>

                <AccordionItem value="item-otp">
                  <AccordionTrigger>OTP Request</AccordionTrigger>

                  <AccordionContent>
                    <EmailTemplate
                      form={form}
                      fieldName="otpTemplate"
                      subjectPlaceholder={DEFAULT_EMAIL_OTP_SUBJECT}
                      bodyPlaceholder={DEFAULT_EMAIL_OTP_BODY}
                      availableTemplateParams={[
                        "APP_NAME",
                        "CODE",
                        "EMAIL",
                        "REDIRECT_URI",
                        "SITE_URL",
                      ]}
                    />
                  </AccordionContent>
                </AccordionItem>

                <AccordionItem value="item-oauth">
                  <AccordionTrigger>OAuth Unlinking</AccordionTrigger>

                  <AccordionContent>
                    <EmailTemplate
                      form={form}
                      fieldName="oauthUnlinkTemplate"
                      subjectPlaceholder={DEFAULT_EMAIL_OAUTH_UNLINK_SUBJECT}
                      bodyPlaceholder={DEFAULT_EMAIL_OAUTH_UNLINK_BODY}
                      availableTemplateParams={[
                        "APP_NAME",
                        "EMAIL",
                        "SITE_URL",
                        "TOKEN",
                      ]}
                    />
                  </AccordionContent>
                </AccordionItem>
              </Accordion>
            </CardContent>
          </Card>

          <div class="flex justify-end gap-4">
            <Dialog
              id="confirm"
              modal={true}
              open={dialogOpen()}
              onOpenChange={setDialogOpen}
            >
              <TestEmailDialog closeDialog={() => setDialogOpen(false)} />

              <Button
                type="button"
                variant="outline"
                onClick={() => setDialogOpen(true)}
              >
                Send Test Email
              </Button>
            </Dialog>

            <form.Subscribe
              selector={(state) => ({
                canSubmit: state.canSubmit,
                isSubmitting: state.isSubmitting,
              })}
            >
              {(state) => {
                return (
                  <Button
                    type="submit"
                    disabled={!state().canSubmit}
                    variant="default"
                  >
                    {state().isSubmitting ? "..." : "Submit"}
                  </Button>
                );
              }}
            </form.Subscribe>
          </div>
        </div>
      </form>
    );
  };

  const emailConfig = () => {
    const c = config.data?.config?.email;
    if (c) {
      // "deep-copy"
      return EmailConfig.decode(EmailConfig.encode(c).finish());
    }

    // Fallback
    return EmailConfig.fromJSON({});
  };

  return <Form config={emailConfig()} />;
}

function TestEmailDialog(props: { closeDialog: () => void }) {
  const user = useStore($user);
  let email: HTMLInputElement | undefined;

  return (
    <DialogContent>
      <form
        method="dialog"
        onSubmit={(e: SubmitEvent) => {
          e.preventDefault();

          const emailAddress = email?.value;
          if (!emailAddress) return;

          adminFetch("/email/test", {
            method: "POST",
            body: JSON.stringify({
              email_address: emailAddress,
            } as TestEmailRequest),
            throwOnError: true,
          });

          props.closeDialog();

          showToast({
            title: `Sent to ${emailAddress}`,
            variant: "success",
          });
        }}
      >
        <DialogTitle>Send Test Email</DialogTitle>

        <div class="my-4 flex flex-col gap-4">
          <p class="text-sm">
            A default test subject and body will be used to avoid abuse.
          </p>

          <TextField class="flex items-center gap-2">
            <TextFieldLabel class="w-[108px]">Email</TextFieldLabel>

            <TextFieldInput
              type="email"
              value={user()?.email ?? ""}
              placeholder="Email"
              autocomplete="username"
              ref={email}
            />
          </TextField>
        </div>

        <DialogFooter>
          <div class="flex w-full justify-between gap-4">
            <Button type="button" onClick={props.closeDialog} variant="outline">
              Close
            </Button>

            <Button type="submit">Send</Button>
          </div>
        </DialogFooter>
      </form>
    </DialogContent>
  );
}

function textLabel(label: string) {
  return () => (
    <div class="w-40">
      <Label>{label}</Label>
    </div>
  );
}

function SmtpEncryptionSelect(props: {
  value: SmtpEncryption | undefined;
  handleChange: (v: SmtpEncryption) => void;
  disabled?: boolean;
}) {
  return (
    <Select<SmtpEncryption | undefined>
      value={props.value}
      disabled={props.disabled}
      options={smtpEncryptionOptions()}
      placeholder={smtpEncryptionLabel(undefined)}
      itemComponent={(props) => (
        <SelectItem item={props.item}>
          {smtpEncryptionLabel(props.item.rawValue)}
        </SelectItem>
      )}
      onChange={(value) => {
        props.handleChange(value ?? SmtpEncryption.SMTP_ENCRYPTION_UNDEFINED);
      }}
    >
      <SelectTrigger>
        <SelectValue<SmtpEncryption>>
          {(_state) => smtpEncryptionLabel(props.value)}
        </SelectValue>
      </SelectTrigger>

      <SelectContent />
    </Select>
  );
}

function smtpEncryptionOptions(): (SmtpEncryption | undefined)[] {
  return [
    // NOTE: STARTTLS, UNDEFINED and undefined are functionally identical.
    // SmtpEncryption.SMTP_ENCRYPTION_STARTTLS,
    // SmtpEncryption.SMTP_ENCRYPTION_UNDEFINED,
    undefined,
    SmtpEncryption.SMTP_ENCRYPTION_TLS,
    SmtpEncryption.SMTP_ENCRYPTION_NONE,
  ];
}

function smtpEncryptionLabel(enc: SmtpEncryption | undefined): string {
  switch (enc) {
    case SmtpEncryption.SMTP_ENCRYPTION_NONE:
      return "None (Plain)";
    case SmtpEncryption.SMTP_ENCRYPTION_TLS:
      return "TLS/SSL";
    // These are functionally identical: Server falls back to starttls.
    case SmtpEncryption.SMTP_ENCRYPTION_STARTTLS:
    case SmtpEncryption.SMTP_ENCRYPTION_UNDEFINED:
    case undefined:
      return "STARTTLS (Default)";
    default:
      return smtpEncryptionToJSON(enc);
  }
}

const flexColStyle = "flex flex-col gap-2";
