<script setup lang="ts">
import { computed, nextTick, onMounted, ref } from 'vue'

interface GalleryImage {
  id: string
  posted_at: number
  caption: string
  filename: string
  width: number
  height: number
  animated: boolean
  original: string
  url: string
  thumb: string
}

interface GalleryGroup {
  id: string
  posted_at: number
  caption: string
  cover: number
  images: GalleryImage[]
}

const PAGE = 12

const groups = ref<GalleryGroup[]>([])
const shown = ref(PAGE)
const openIndex = ref<number | null>(null)
const variant = ref(0)
const dialog = ref<HTMLDialogElement | null>(null)

const visible = computed(() => groups.value.slice(0, shown.value))
const current = computed(() =>
  openIndex.value === null ? null : groups.value[openIndex.value] ?? null
)
const currentImage = computed(() => current.value?.images[variant.value] ?? null)

onMounted(async () => {
  try {
    const res = await fetch('/api/gallery')
    if (res.ok) groups.value = await res.json()
  } catch {
    groups.value = []
  }
})

function cover(g: GalleryGroup) {
  return g.images[g.cover] ?? g.images[0]
}

/** Portrait pieces take two rows, wide ones two columns. */
function tileClass(g: GalleryGroup) {
  const img = cover(g)
  const ratio = img.width / Math.max(img.height, 1)
  if (ratio < 0.72) return 'tall'
  if (ratio > 1.45) return 'wide'
  return ''
}

const dateFmt = new Intl.DateTimeFormat(undefined, { year: 'numeric', month: 'short', day: 'numeric' })
function formatDate(ms: number) {
  return dateFmt.format(new Date(ms))
}

async function open(index: number) {
  openIndex.value = index
  variant.value = groups.value[index].cover
  await nextTick()
  if (!dialog.value?.open) dialog.value?.showModal()
}

function close() {
  dialog.value?.close()
}

function onClosed() {
  openIndex.value = null
}

function step(delta: number) {
  if (openIndex.value === null) return
  const n = groups.value.length
  const next = (openIndex.value + delta + n) % n
  if (next >= shown.value) shown.value = next + 1
  openIndex.value = next
  variant.value = groups.value[next].cover
}

function onKey(e: KeyboardEvent) {
  if (e.key === 'ArrowRight') step(1)
  else if (e.key === 'ArrowLeft') step(-1)
  else if (current.value && /^[1-9]$/.test(e.key)) {
    const i = Number(e.key) - 1
    if (i < current.value.images.length) variant.value = i
  } else return
  e.preventDefault()
}

/** Close when the backdrop (the dialog element itself) is clicked. */
function onDialogClick(e: MouseEvent) {
  if (e.target === dialog.value) close()
}
</script>

<template>
  <section v-if="groups.length" class="gallery-section" aria-labelledby="gallery-title">
    <div class="gallery-head">
      <h2 id="gallery-title">Gallery</h2>
      <p>
        Art by Venox, come visit us on
        <a href="https://discord.gg/DqSTjtcqCN" target="_blank" rel="noopener noreferrer">Discord</a>
        to leave a cool emoji reaction or something.
      </p>
    </div>

    <ul class="gallery-grid">
      <li v-for="(g, i) in visible" :key="g.id" :class="['gallery-tile', tileClass(g)]">
        <button
          type="button"
          class="tile-button"
          :aria-label="`Open ${g.caption || 'artwork'} from ${formatDate(g.posted_at)}`"
          @click="open(i)"
        >
          <img
            :src="cover(g).thumb"
            :alt="g.caption || 'Artwork by Venox'"
            :width="cover(g).width"
            :height="cover(g).height"
            loading="lazy"
            decoding="async"
          />
          <span v-if="g.images.length > 1" class="tile-badge">
            {{ g.images.length }} versions
          </span>
          <span v-else-if="cover(g).animated" class="tile-badge">GIF</span>
          <span v-if="g.caption" class="tile-caption"><span>{{ g.caption }}</span></span>
        </button>
      </li>
    </ul>

    <button
      v-if="shown < groups.length"
      type="button"
      class="gallery-more"
      @click="shown += PAGE"
    >
      Show more ({{ groups.length - shown }} left)
    </button>

    <dialog
      ref="dialog"
      class="lightbox"
      aria-labelledby="lightbox-caption"
      @close="onClosed"
      @click="onDialogClick"
      @keydown="onKey"
    >
      <template v-if="current && currentImage">
        <div class="lb-stage">
          <button type="button" class="lb-nav prev" aria-label="Previous piece" @click="step(-1)">‹</button>
          <img
            :key="currentImage.id"
            :src="currentImage.url"
            :alt="current.caption || 'Artwork by Venox'"
            :width="currentImage.width"
            :height="currentImage.height"
            class="lb-image"
          />
          <button type="button" class="lb-nav next" aria-label="Next piece" @click="step(1)">›</button>
        </div>

        <div class="lb-info">
          <div v-if="current.images.length > 1" class="lb-variants" role="group" aria-label="Versions">
            <button
              v-for="(img, vi) in current.images"
              :key="img.id"
              type="button"
              :class="['lb-variant', { active: vi === variant }]"
              :aria-pressed="vi === variant"
              :aria-label="`Version ${vi + 1}`"
              @click="variant = vi"
            >
              <img :src="img.thumb" alt="" />
            </button>
          </div>
          <div class="lb-text">
            <p id="lightbox-caption" class="lb-caption">
              {{ currentImage.caption || current.caption || 'Untitled' }}
            </p>
            <p class="lb-meta">
              {{ formatDate(currentImage.posted_at) }}
              <template v-if="current.images.length > 1">
                · version {{ variant + 1 }} of {{ current.images.length }}
              </template>
              · {{ currentImage.width }}×{{ currentImage.height }}
              · <a :href="currentImage.original" target="_blank" rel="noopener">original file</a>
            </p>
          </div>
        </div>

        <button type="button" class="lb-close" aria-label="Close" @click="close">×</button>
      </template>
    </dialog>
  </section>
</template>

<style scoped>
.gallery-section {
  margin: 0 0 3rem 0;
}
.gallery-head {
  display: flex;
  align-items: baseline;
  justify-content: space-between;
  flex-wrap: wrap;
  gap: 0.25rem 1.5rem;
  margin-bottom: 1.5rem;
}
.gallery-head h2 {
  margin: 0;
  color: rgb(var(--vnx-pink));
  font-family: var(--font-vnx);
  font-size: 2rem;
}
.gallery-head p a {
  color: rgb(var(--vnx-pink));
}
.gallery-head p {
  margin: 0;
  color: rgba(var(--vnx-white), 0.7);
  font-family: var(--font-vnx);
}

.gallery-grid {
  list-style: none;
  margin: 0;
  padding: 0;
  display: grid;
  grid-template-columns: repeat(auto-fill, minmax(200px, 1fr));
  grid-auto-rows: 220px;
  grid-auto-flow: dense;
  gap: 1rem;
}
.gallery-tile.tall { grid-row: span 2; }
.gallery-tile.wide { grid-column: span 2; }

.tile-button {
  position: relative;
  display: block;
  width: 100%;
  height: 100%;
  padding: 0;
  border: 0;
  border-top: 4px solid rgb(var(--vnx-pink));
  border-radius: 16px;
  overflow: hidden;
  cursor: zoom-in;
  background: rgb(var(--vnx-fg));
  transition: transform 0.2s, box-shadow 0.2s;
}
.tile-button:hover,
.tile-button:focus-visible {
  transform: translateY(-3px);
  box-shadow: 0 8px 24px rgba(0, 0, 0, 0.45);
}
.tile-button:focus-visible {
  outline: 3px solid rgb(var(--vnx-highlight));
  outline-offset: 2px;
}
.tile-button img {
  display: block;
  width: 100%;
  height: 100%;
  object-fit: cover;
}
.tile-badge {
  position: absolute;
  top: 0.6rem;
  right: 0.6rem;
  padding: 0.2rem 0.6rem;
  border-radius: 999px;
  background: rgba(var(--vnx-black), 0.85);
  color: rgb(var(--vnx-pink));
  font-family: var(--font-vnx);
  font-size: 0.8rem;
  font-weight: bold;
}
.tile-caption {
  position: absolute;
  inset: auto 0 0 0;
  padding: 1.6rem 0.8rem 0.6rem;
  background: linear-gradient(transparent, rgba(0, 0, 0, 0.8));
  color: rgb(var(--vnx-white));
  font-family: var(--font-vnx);
  font-size: 0.9rem;
  text-align: left;
  opacity: 0;
  transition: opacity 0.2s;
}
.tile-caption > span {
  display: -webkit-box;
  -webkit-line-clamp: 2;
  -webkit-box-orient: vertical;
  overflow: hidden;
}
.tile-button:hover .tile-caption,
.tile-button:focus-visible .tile-caption {
  opacity: 1;
}

.gallery-more {
  display: block;
  margin: 1.5rem auto 0;
  padding: 0.7rem 1.6rem;
  border: 2px solid rgb(var(--vnx-pink));
  border-radius: 999px;
  background: transparent;
  color: rgb(var(--vnx-pink));
  font-family: var(--font-vnx);
  font-size: 1rem;
  font-weight: bold;
  cursor: pointer;
}
.gallery-more:hover { background: rgba(var(--vnx-pink), 0.15); }

/* ---------------------------------------------------------------- lightbox */
.lightbox {
  width: min(96vw, 1400px);
  height: min(94vh, 1100px);
  max-width: none;
  max-height: none;
  padding: 0;
  border: 1px solid rgba(var(--vnx-pink), 0.4);
  border-radius: 18px;
  background: rgb(var(--vnx-bg));
  color: rgb(var(--vnx-white));
  overflow: hidden;
}
.lightbox[open] {
  display: flex;
  flex-direction: column;
}
.lightbox::backdrop {
  background: rgba(0, 0, 0, 0.82);
}
.lb-stage {
  position: relative;
  flex: 1;
  min-height: 0;
  display: flex;
  align-items: center;
  justify-content: center;
  padding: 1rem 3.5rem;
}
.lb-image {
  max-width: 100%;
  max-height: 100%;
  width: auto;
  height: auto;
  object-fit: contain;
  border-radius: 8px;
}
.lb-nav,
.lb-close {
  position: absolute;
  border: 0;
  border-radius: 50%;
  background: rgba(var(--vnx-fg), 0.9);
  color: rgb(var(--vnx-white));
  font-size: 1.8rem;
  line-height: 1;
  width: 2.6rem;
  height: 2.6rem;
  cursor: pointer;
}
.lb-nav:hover,
.lb-close:hover { background: rgb(var(--vnx-pink)); color: rgb(var(--vnx-black)); }
.lb-nav { top: 50%; transform: translateY(-50%); }
.lb-nav.prev { left: 0.6rem; }
.lb-nav.next { right: 0.6rem; }
.lb-close { top: 0.6rem; right: 0.6rem; }

.lb-info {
  display: flex;
  align-items: center;
  gap: 1.2rem;
  padding: 0.9rem 1.2rem 1.1rem;
  border-top: 1px solid rgba(var(--vnx-white), 0.1);
  background: rgb(var(--vnx-mg));
  font-family: var(--font-vnx);
}
.lb-variants {
  display: flex;
  gap: 0.5rem;
  flex-shrink: 0;
}
.lb-variant {
  width: 58px;
  height: 58px;
  padding: 0;
  border: 2px solid transparent;
  border-radius: 10px;
  overflow: hidden;
  background: rgb(var(--vnx-fg));
  cursor: pointer;
  opacity: 0.6;
}
.lb-variant.active { border-color: rgb(var(--vnx-pink)); opacity: 1; }
.lb-variant:hover { opacity: 1; }
.lb-variant img { width: 100%; height: 100%; object-fit: cover; display: block; }
.lb-text { min-width: 0; }
.lb-caption {
  margin: 0 0 0.25rem;
  white-space: pre-line;
  max-height: 4.5em;
  overflow-y: auto;
}
.lb-meta {
  margin: 0;
  color: rgba(var(--vnx-white), 0.6);
  font-size: 0.85rem;
}
.lb-meta a { color: rgb(var(--vnx-pink)); }

@media (max-width: 700px) {
  .gallery-grid {
    grid-template-columns: repeat(2, 1fr);
    grid-auto-rows: 160px;
    gap: 0.7rem;
  }
  .gallery-tile.wide { grid-column: span 2; }
  .lb-stage { padding: 0.5rem; }
  .lb-nav { top: auto; bottom: 0.5rem; transform: none; }
  .lb-info { flex-direction: column; align-items: flex-start; gap: 0.6rem; }
}
@media (prefers-reduced-motion: reduce) {
  .tile-button, .tile-caption { transition: none; }
}
</style>
