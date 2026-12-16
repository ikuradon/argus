<script lang="ts">
  // The Argus mark B (brand/logo.svg: a central eye ringed by six small eyes), the same at every
  // size. Inline, so it needs no request; decorative, the brand name is next to it.
  let { size = 28 }: { size?: number } = $props();
  const uid = $props.id();
  const id = `logo-${uid}`;
</script>

<svg class="logo" width={size} height={size} viewBox="0 0 64 64" aria-hidden="true" focusable="false">
  <defs>
    <linearGradient {id} x1="0" y1="0" x2="1" y2="1">
      <stop offset="0" stop-color="#139C99" /><stop offset="1" stop-color="#0A5E60" />
    </linearGradient>
  </defs><rect width="64" height="64" rx="15" fill="url(#{id})" /><g fill="#fff">
    <circle cx="32" cy="13" r="4" /><circle cx="48.5" cy="22.5" r="4" /><circle cx="48.5" cy="41.5" r="4" /><circle
      cx="32"
      cy="51"
      r="4"
    /><circle cx="15.5" cy="41.5" r="4" />
  </g><circle cx="15.5" cy="22.5" r="4" fill="#F5A83A" /><circle
    cx="32"
    cy="32"
    r="9.5"
    fill="none"
    stroke="#fff"
    stroke-width="4.5"
  /><circle cx="32" cy="32" r="3.6" fill="#F5A83A" />
</svg>
