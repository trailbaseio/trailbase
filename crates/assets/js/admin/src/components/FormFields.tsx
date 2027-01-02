/* eslint-disable @typescript-eslint/no-explicit-any */
import { createSignal, Match, Switch, Show } from "solid-js";
import type { JSX } from "solid-js";
import { createForm } from "@tanstack/solid-form";
import type { FieldApi } from "@tanstack/solid-form";
import { TbOutlineEye } from "solid-icons/tb";

import { cn, tryParseInt, tryParseFloat, tryParseBigInt } from "@/lib/utils";

import { IconButton } from "@/components/IconButton";
import { Checkbox } from "@/components/ui/checkbox";
import { Label } from "@/components/ui/label";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import {
  NumberField,
  NumberFieldDecrementTrigger,
  NumberFieldGroup,
  NumberFieldIncrementTrigger,
  NumberFieldInput,
  NumberFieldLabel,
} from "@/components/ui/number-field";
import {
  TextField,
  TextFieldLabel,
  TextFieldInput,
  TextFieldTextArea,
  type TextFieldType,
} from "@/components/ui/text-field";

export { type AnyFieldApi } from "@tanstack/solid-form";

// A typed form field where FieldT = TFormData[Key].
// prettier-ignore
export type FieldApiT<FieldT> = FieldApi<
  /*TFormData=*/any, /*Key=*/any, FieldT, any, any, any, any, any, any, any, any, any, any, any, any, any, any, any, any, any, any, any, any>;

// eslint-disable-next-line @typescript-eslint/no-unused-vars
function formApiTHelper<TFormData>() {
  return createForm(() => ({ defaultValues: {} as TFormData }));
}

export type FormApiT<TFormData> = ReturnType<typeof formApiTHelper<TFormData>>;

type TextFieldOptions = {
  disabled?: boolean;
  type?: TextFieldType;
  pattern?: string | RegExp;

  label: () => JSX.Element;
  info?: JSX.Element;
  autocomplete?: string;

  // Optional placeholder string for absent values, e.g. "NULL". Optional only option.
  placeholder?: string;

  onInput?: (e: Event) => void;
};

export function buildTextFormField(opts: TextFieldOptions) {
  const externDisable = opts.disabled ?? false;

  return function builder(field: () => FieldApiT<string>) {
    return (
      <TextField class="w-full">
        <div
          class={cn("grid items-center", gapStyle)}
          style={{ "grid-template-columns": "auto 1fr" }}
        >
          <TextFieldLabel>{opts.label()}</TextFieldLabel>

          <TextFieldInput
            disabled={externDisable}
            type={opts.type ?? "text"}
            pattern={opts.pattern}
            value={field().state.value ?? ""}
            placeholder={opts.placeholder}
            onBlur={field().handleBlur}
            autocomplete={opts.autocomplete}
            autocorrect={opts.type === "password" ? "off" : undefined}
            onChange={(e: Event) => {
              const value: string = (e.target as HTMLInputElement).value;
              field().handleChange(value as string);
            }}
            onInput={opts.onInput}
            data-testid="input"
          />

          <GridFieldInfo field={field()} />

          <InfoColumn info={opts.info} />
        </div>
      </TextField>
    );
  };
}

/// Used for proto Settings. Empty field is the same as absent.
export function buildOptionalTextFormField(opts: TextFieldOptions) {
  return function builder(field: () => FieldApiT<string | undefined>) {
    return (
      <TextField class="w-full">
        <div
          class={cn("grid items-center", gapStyle)}
          style={{ "grid-template-columns": "auto 1fr" }}
        >
          <TextFieldLabel>{opts.label()}</TextFieldLabel>

          <TextFieldInput
            disabled={opts.disabled ?? false}
            type={opts.type ?? "text"}
            pattern={opts.pattern}
            value={field().state.value ?? ""}
            placeholder={opts.placeholder}
            onBlur={field().handleBlur}
            autocomplete={opts.autocomplete}
            autocorrect={opts.type === "password" ? "off" : undefined}
            onChange={(e: Event) => {
              const value = (e.target as HTMLInputElement).value;
              field().handleChange(value || undefined);
            }}
            onInput={opts.onInput}
            data-testid="input"
          />

          <GridFieldInfo field={field()} />
          <InfoColumn info={opts.info} />
        </div>
      </TextField>
    );
  };
}

/// Used for repeated proto string fields, entered as a whitespace-separated list.
export function buildStringListFormField(
  opts: Omit<TextFieldOptions, "type" | "pattern">,
) {
  return function builder(field: () => FieldApiT<string[]>) {
    return (
      <TextField class="w-full">
        <div
          class={cn("grid items-center", gapStyle)}
          style={{ "grid-template-columns": "auto 1fr" }}
        >
          <TextFieldLabel>{opts.label()}</TextFieldLabel>

          <TextFieldInput
            disabled={opts.disabled ?? false}
            type="text"
            value={(field().state.value ?? []).join(" ")}
            placeholder={opts.placeholder}
            onBlur={field().handleBlur}
            autocomplete={opts.autocomplete}
            onChange={(e: Event) => {
              const value = (e.target as HTMLInputElement).value;
              field().handleChange(value.split(/\s+/).filter((s) => s !== ""));
            }}
            onInput={opts.onInput}
            data-testid="input"
          />

          <GridFieldInfo field={field()} />
          <InfoColumn info={opts.info} />
        </div>
      </TextField>
    );
  };
}

export function buildSecretFormField(
  opts: Omit<TextFieldOptions, "type" | "pattern">,
) {
  const [type, setType] = createSignal<TextFieldType>("password");

  return function builder(field: () => FieldApiT<string>) {
    return (
      <TextField class="w-full">
        <div
          class={cn("grid items-center", gapStyle)}
          style={{ "grid-template-columns": "auto 1fr" }}
        >
          <TextFieldLabel>{opts.label()}</TextFieldLabel>

          <div class="flex items-center gap-2">
            <TextFieldInput
              disabled={opts.disabled ?? false}
              type={type()}
              value={field().state.value}
              onBlur={field().handleBlur}
              autocomplete={opts.autocomplete ?? "off"}
              autocorrect="off"
              onChange={(e: Event) => {
                field().handleChange((e.target as HTMLInputElement).value);
              }}
              onInput={opts.onInput}
            />

            <IconButton
              disabled={opts.disabled}
              onClick={() => {
                setType(type() === "password" ? "text" : "password");
              }}
            >
              <TbOutlineEye />
            </IconButton>
          </div>

          <GridFieldInfo field={field()} />

          <InfoColumn info={opts.info} />
        </div>
      </TextField>
    );
  };
}

/// Used for proto Settings. Empty field is the same as absent.
export function buildOptionalSecretFormField(
  opts: Omit<TextFieldOptions, "type" | "pattern">,
) {
  const [type, setType] = createSignal<TextFieldType>("password");

  return function builder(field: () => FieldApiT<string | undefined>) {
    return (
      <TextField class="w-full">
        <div
          class={cn("grid items-center", gapStyle)}
          style={{ "grid-template-columns": "auto 1fr" }}
        >
          <TextFieldLabel>{opts.label()}</TextFieldLabel>

          <div class="flex items-center gap-2">
            <TextFieldInput
              disabled={opts.disabled ?? false}
              type={type()}
              value={field().state.value}
              onBlur={field().handleBlur}
              autocomplete={opts.autocomplete ?? "off"}
              autocorrect="off"
              onChange={(e: Event) => {
                field().handleChange(
                  (e.target as HTMLInputElement).value || undefined,
                );
              }}
              onInput={opts.onInput}
            />

            <IconButton
              disabled={opts.disabled}
              onClick={() => {
                setType(type() === "password" ? "text" : "password");
              }}
            >
              <TbOutlineEye />
            </IconButton>
          </div>

          <GridFieldInfo field={field()} />

          <InfoColumn info={opts.info} />
        </div>
      </TextField>
    );
  };
}

type TextAreaOptions = Omit<TextFieldOptions, "type" | "pattern"> & {
  class?: string;
  // Height in number of lines of the text area.
  rows?: number;
};

export function buildOptionalTextAreaFormField(opts: TextAreaOptions) {
  return function builder(field: () => FieldApiT<string | undefined>) {
    return (
      <TextField class="w-full">
        <div
          class={cn("grid w-full items-center", gapStyle)}
          style={{ "grid-template-columns": "auto 1fr" }}
        >
          <TextFieldLabel>{opts.label()}</TextFieldLabel>

          <TextFieldTextArea
            class={opts.class}
            rows={opts.rows}
            placeholder={opts.placeholder}
            disabled={opts?.disabled ?? false}
            value={field().state.value}
            onBlur={field().handleBlur}
            onChange={(e: Event) => {
              const value = (e.target as HTMLInputElement).value;
              field().handleChange(value || undefined);
            }}
            onInput={opts.onInput}
          />

          <GridFieldInfo field={field()} />

          <InfoColumn info={opts.info} />
        </div>
      </TextField>
    );
  };
}

type NumberFieldOptions = {
  disabled?: boolean;
  label: () => JSX.Element;

  info?: JSX.Element;
  placeholder?: string;
  min?: number;
  max?: number;
  format?: boolean;
};

/// Used for proto Settings. Empty field is the same as absent.
///
/// Prefer `buildOptionalIntegerFormField` and `buildOptionalFloatFormField`.
/// This is currently used for smaller integers, e.g. uint32 as opposed to bigint.
export function buildOptionalSmallIntegerFormField(opts: NumberFieldOptions) {
  return function builder(field: () => FieldApiT<number | undefined>) {
    const value = () => {
      const v = field().state.value;
      return v ? Number(v) : undefined;
    };

    return (
      <NumberField
        class="w-full"
        disabled={opts.disabled ?? false}
        value={value()}
        onRawValueChange={(value: number) => {
          field().handleChange(value);
        }}
        format={opts.format}
        step={1}
        minValue={opts.min}
        maxValue={opts.max}
        allowedInput={/-?\d?/}
      >
        <div
          class={cn("grid items-center", gapStyle)}
          style={{ "grid-template-columns": "auto 1fr" }}
        >
          <NumberFieldLabel>{opts.label()}</NumberFieldLabel>

          <NumberFieldGroup>
            <NumberFieldInput
              placeholder={opts.placeholder}
              onBlur={field().handleBlur}
              data-testid="input"
            />
            <NumberFieldIncrementTrigger />
            <NumberFieldDecrementTrigger />
          </NumberFieldGroup>

          <GridFieldInfo field={field()} />

          <InfoColumn info={opts.info} />
        </div>
      </NumberField>
    );
  };
}

/// Used for proto Settings. Empty field is the same as absent.
export function buildOptionalIntegerFormField(opts: NumberFieldOptions) {
  return function builder(field: () => FieldApiT<bigint | undefined>) {
    const value = () => {
      const v = field().state.value;
      return v ? Number(v) : undefined;
    };

    return (
      <NumberField
        class="w-full"
        disabled={opts.disabled ?? false}
        value={value()}
        onRawValueChange={(value: number) => {
          field().handleChange(BigInt(value));
        }}
        format={opts.format}
        step={1}
        minValue={opts.min}
        maxValue={opts.max}
        allowedInput={/-?[\d,.]?/}
      >
        <div
          class={cn("grid items-center", gapStyle)}
          style={{ "grid-template-columns": "auto 1fr" }}
        >
          <NumberFieldLabel>{opts.label()}</NumberFieldLabel>

          <NumberFieldGroup>
            <NumberFieldInput
              placeholder={opts.placeholder}
              onBlur={field().handleBlur}
              data-testid="input"
            />
            <NumberFieldIncrementTrigger />
            <NumberFieldDecrementTrigger />
          </NumberFieldGroup>

          <GridFieldInfo field={field()} />

          <InfoColumn info={opts.info} />
        </div>
      </NumberField>
    );
  };
}

/// Used for proto Settings. Empty field is the same as absent.
export function buildOptionalFloatFormField(opts: NumberFieldOptions) {
  return function builder(field: () => FieldApiT<number | undefined>) {
    return (
      <TextField class="w-full">
        <div
          class={cn("grid items-center", gapStyle)}
          style={{ "grid-template-columns": "auto 1fr" }}
        >
          <TextFieldLabel>{opts.label()}</TextFieldLabel>

          <TextFieldInput
            disabled={opts.disabled ?? false}
            type={"text"}
            pattern={floatPattern.source}
            value={field().state.value?.toString() ?? ""}
            placeholder={opts.placeholder}
            onBlur={field().handleBlur}
            onChange={(e: Event) => {
              const value = (e.target as HTMLInputElement).value;
              field().handleChange(tryParseFloat(value));
            }}
            data-testid="input"
          />

          <GridFieldInfo field={field()} />

          <InfoColumn info={opts.info} />
        </div>
      </TextField>
    );
  };
}

export function buildBoolFormField(props: { label: () => JSX.Element }) {
  return function builder(field: () => FieldApiT<boolean>) {
    return (
      <div class="flex w-full justify-end gap-4">
        <Label class="text-sm leading-none font-medium peer-disabled:cursor-not-allowed peer-disabled:opacity-70">
          {props.label()}
        </Label>

        <Checkbox
          checked={field().state.value}
          onBlur={field().handleBlur}
          onChange={field().handleChange}
        />
      </div>
    );
  };
}

export function buildOptionalBoolFormField(opts: {
  label: () => JSX.Element;
  info?: JSX.Element;
}) {
  return function builder(field: () => FieldApiT<boolean | undefined>) {
    return (
      <div
        class={`grid items-center ${gapStyle}`}
        style={{ "grid-template-columns": "auto 1fr" }}
      >
        <Label class="text-sm leading-none font-medium peer-disabled:cursor-not-allowed peer-disabled:opacity-70">
          {opts.label()}
        </Label>

        <Checkbox
          checked={field().state.value}
          onBlur={field().handleBlur}
          onChange={field().handleChange}
        />

        <InfoColumn info={opts.info} />
      </div>
    );
  };
}

export function SelectOneOf<T = string>(props: {
  options: T[];
  value: T;
  onChange: (v: T) => void;
  handleBlur: () => void;
  disabled?: boolean;
  label: () => JSX.Element;
}) {
  return (
    <div
      class={cn("grid w-full items-center", gapStyle)}
      style={{ "grid-template-columns": "auto 1fr" }}
    >
      <Label>{props.label()}</Label>

      <Select<T>
        required={true}
        multiple={false}
        value={props.value}
        onBlur={props.handleBlur}
        onChange={(v: T | null) => {
          // Note that kobalte's single select field allows unselecting (by
          // clicking the selected option again). We don't want/need that. Not
          // changing the state on 'null', effectively disables unselecting.
          if (v !== null) {
            props.onChange(v);
          }
        }}
        options={props.options}
        itemComponent={(props) => (
          <SelectItem item={props.item}>{`${props.item.rawValue}`}</SelectItem>
        )}
        disabled={props?.disabled}
      >
        <SelectTrigger>
          <SelectValue<string>>{(state) => state.selectedOption()}</SelectValue>
        </SelectTrigger>

        <SelectContent />
      </Select>
    </div>
  );
}

export function FieldInfo<T>(props: { field: FieldApiT<T> }) {
  const meta = () => props.field.state.meta;
  return (
    <Switch>
      <Match when={meta().errors.length > 0}>
        <em class="text-sm text-red-700">{meta().errors}</em>
      </Match>

      <Match when={meta().isValidating}>Validating...</Match>
    </Switch>
  );
}

export function GridFieldInfo<T>(props: { field: FieldApiT<T> }) {
  const show = () => {
    const meta = props.field.state.meta;
    return meta.errors.length > 0 || meta.isValidating;
  };

  return (
    <Show when={show()}>
      <div class="text-muted-foreground col-start-2 ml-2 text-sm">
        <FieldInfo {...props} />
      </div>
    </Show>
  );
}

function InfoColumn(props: { info: JSX.Element | undefined }) {
  return (
    <Show when={props.info}>
      <div class="col-start-2 text-sm">{props.info}</div>
    </Show>
  );
}

export function notEmptyValidator() {
  return {
    onChange: ({ value }: { value: string | undefined }) => {
      if (!value) {
        if (import.meta.env.DEV) {
          return `Must not be empty. Undefined: ${value === undefined}`;
        }
        return "Must not be empty";
      }
    },
  };
}

export function unsetOrNotEmptyValidator() {
  return {
    onChange: ({ value }: { value: string | undefined }) => {
      if (value === undefined) return undefined;

      if (!value) {
        return "Must not be empty";
      }
    },
  };
}

export function unsetOrValidUrl() {
  return {
    onChange: ({ value }: { value: string | undefined }) => {
      if (value === undefined) return undefined;

      try {
        new URL(value);
      } catch (e) {
        if (e instanceof TypeError) {
          return `${e.message}: '${value}'`;
        }
        return `${e}: '${value}'`;
      }
    },
  };
}

export function largerThanZero() {
  return {
    onChange: ({ value }: { value: number | undefined }) => {
      if (!value || value <= 0) {
        return "Must be positive";
      }
    },
  };
}

export function unsetOrLargerThanZero() {
  return {
    onChange: ({ value }: { value: number | undefined }) => {
      if (value === undefined) return;

      if (value <= 0) {
        return "Must be positive";
      }
    },
  };
}

export const gapStyle = "gap-x-2 gap-y-1";
export const floatPattern = /^[+\\-]?[0-9]*[.]?[0-9]+$/;
export const intPattern = /^[+\\-]?[0-9]+$/;
export const uintPattern = /^[+]?[0-9]+$/;
