// Admin Toolkit settings: edits settings.json `toolkit` through /api/admin/settings.
const TOOLKIT_FEATURE_GROUPS = [
    {
        name: 'Gallery',
        description: 'Control how the main gallery loads and renders its posts.',
        features: [
            {
                id: 'bigger-previews',
                label: 'Bigger gallery previews',
                description: 'Use larger tiles and adapt the gallery grid to the chosen tile size.',
                settings: [
                    {
                        key: 'size', type: 'select', label: 'Tile size', default: '240',
                        options: [
                            { value: '160', label: 'Small (160px)' },
                            { value: '200', label: 'Medium (200px)' },
                            { value: '240', label: 'Large (240px)' },
                            { value: '300', label: 'Extra large (300px)' },
                            { value: '360', label: 'Huge (360px)' },
                            { value: '432', label: 'Giant (432px)' },
                            { value: '512', label: 'Maximum (512px)' },
                        ],
                    },
                ],
            },
            {
                id: 'sharp-tiles',
                label: 'Sharp large previews (load full files)',
                description: 'Render tiles near the viewport from the full file when the 300px server thumbnail would look soft.',
                settings: [
                    {
                        key: 'mode', type: 'select', label: 'When', default: 'auto',
                        options: [
                            { value: 'auto', label: 'Auto - tiles bigger than the 300px thumbnail' },
                            { value: 'always', label: 'Always render from the full file' },
                            { value: 'off', label: 'Never (thumbnails only)' },
                        ],
                    },
                    {
                        key: 'maxSize', type: 'select', label: 'Hi-res render cap', default: '1024',
                        options: [
                            { value: '512', label: '512px (lightest)' },
                            { value: '768', label: '768px' },
                            { value: '1024', label: '1024px' },
                            { value: '1440', label: '1440px (sharpest, heaviest)' },
                        ],
                    },
                    {
                        key: 'parallel', type: 'select', label: 'Parallel fetches', default: '2',
                        options: [
                            { value: '1', label: '1 (gentlest)' },
                            { value: '2', label: '2 (default)' },
                            { value: '3', label: '3' },
                            { value: '4', label: '4 (faster, harder on the server)' },
                            { value: '6', label: '6 (fastest, hardest on the server)' },
                        ],
                    },
                ],
            },
            {
                id: 'infinite-scroll',
                label: 'Infinite scroll (gallery)',
                description: 'Append the next page as you scroll, using the current search, filters and sort.',
                settings: [
                    {
                        key: 'distance', type: 'select', label: 'Next page', default: '800',
                        options: [
                            { value: '400', label: '400px before the end' },
                            { value: '800', label: '800px before the end' },
                            { value: '1200', label: '1200px before the end' },
                            { value: '2000', label: '2000px (preload early)' },
                        ],
                    },
                    {
                        key: 'limit', type: 'select', label: 'Items per request', default: '500',
                        options: [
                            { value: '200', label: '200 (server default)' },
                            { value: '500', label: '500 (default)' },
                            { value: '1000', label: '1000 (heavy)' },
                            { value: '2000', label: '2000 (very heavy)' },
                            { value: '5000', label: '5000 (maximum)' },
                        ],
                    },
                    {
                        key: 'pager', type: 'select', label: 'Page bar', default: 'hide',
                        options: [
                            { value: 'hide', label: 'Hidden (infinite scroll)' },
                            { value: 'show', label: 'Show the page numbers' },
                        ],
                    },
                ],
            },
            {
                id: 'hide-child-posts',
                label: 'Only parents (hide child posts)',
                description: 'Hide child posts in the main gallery so only parent posts are shown.',
                settings: [],
            },
            {
                id: 'child-count-badge',
                label: 'Child count badge on parent tiles',
                description: 'Show the total number of posts in a parent set (parent + children) on its gallery tile.',
                settings: [],
            },
            {
                id: 'post-meta',
                label: 'Bulk copy / paste metadata (parent to child)',
                description: 'Adds Copy Metadata, Paste Metadata and Copy Metadata to Children to the admin bulk action bar.',
                settings: [
                    {
                        key: 'tags', type: 'select', label: 'Pasted tags', default: 'merge',
                        options: [
                            { value: 'merge', label: "Add to the child's tags" },
                            { value: 'replace', label: 'Replace all tags' },
                        ],
                    },
                ],
            },
        ],
    },
    {
        name: 'Upload',
        description: 'Options for the media management upload and URL import workflow.',
        features: [
            {
                id: 'booru-meta-only',
                label: 'Booru import: metadata only (no image)',
                description: 'Pasting a booru post link fills tags, rating, source and description without downloading the picture. Uncheck the box in URL Import for a single session if needed.',
                settings: [],
            },
        ],
    },
    {
        name: 'Media',
        description: 'Extra actions and layout behavior on media pages.',
        features: [
            {
                id: 'save-as-jpg',
                label: 'Download JPG / PNG / WEBP button',
                description: 'Adds a conversion download button next to Download on media pages.',
                settings: [
                    {
                        key: 'format', type: 'select', label: 'Format', default: 'jpeg',
                        options: [
                            { value: 'jpeg', label: 'JPG' },
                            { value: 'png', label: 'PNG (lossless)' },
                            { value: 'webp', label: 'WEBP' },
                        ],
                    },
                    {
                        key: 'quality', type: 'range', label: 'Quality', default: 92,
                        min: 50, max: 100, step: 1, unit: '%',
                    },
                ],
            },
            {
                id: 'prefetch-neighbours',
                label: 'Prefetch previous / next media',
                description: 'Prefetch the adjacent media files and warm their metadata before you navigate.',
                settings: [],
            },
            {
                id: 'collapse-memory',
                label: 'Remember collapsed sections',
                description: 'Remember whether the hierarchy, edit tags and suggested tags sections were open or closed.',
                settings: [],
            },
            {
                id: 'sticky-sidebar',
                label: 'Sticky info sidebar',
                description: 'Keep the information sidebar in view while scrolling media pages on desktop.',
                settings: [],
            },
            {
                id: 'copy-tools',
                label: 'Copy tags / source / filename',
                description: 'Adds Copy Tags, Copy Source and Copy Filename buttons to the media information panel.',
                settings: [],
            },
        ],
    },
];

class AdminToolkit {
    constructor(adminPanel) {
        this.app = adminPanel;
        this.config = null;
        this._bound = false;
    }

    static defaultConfig() {
        const features = {};
        for (const group of TOOLKIT_FEATURE_GROUPS) {
            for (const feature of group.features) {
                const settings = {};
                for (const spec of feature.settings || []) settings[spec.key] = spec.default;
                features[feature.id] = { enabled: true, settings };
            }
        }
        return { features, booru_meta_only: true };
    }

    static normalizeConfig(raw) {
        const base = AdminToolkit.defaultConfig();
        if (!raw || typeof raw !== 'object') return base;
        const savedFeatures = raw.features && typeof raw.features === 'object' ? raw.features : {};
        for (const [id, feature] of Object.entries(base.features)) {
            const saved = savedFeatures[id];
            if (!saved || typeof saved !== 'object') continue;
            if (typeof saved.enabled === 'boolean') feature.enabled = saved.enabled;
            const savedSettings = saved.settings && typeof saved.settings === 'object' ? saved.settings : {};
            for (const key of Object.keys(feature.settings)) {
                if (savedSettings[key] !== undefined && savedSettings[key] !== null) {
                    feature.settings[key] = savedSettings[key];
                }
            }
        }
        if (raw.booru_meta_only === false) base.features['booru-meta-only'].enabled = false;
        else if (raw.booru_meta_only === true) base.features['booru-meta-only'].enabled = true;
        // Legacy flat shape: { on: { featureId: bool }, s: { 'featureId.key': value } }.
        if (raw.on && typeof raw.on === 'object') {
            for (const [id, enabled] of Object.entries(raw.on)) {
                if (base.features[id] && typeof enabled === 'boolean') base.features[id].enabled = enabled;
            }
        }
        if (raw.s && typeof raw.s === 'object') {
            for (const [path, value] of Object.entries(raw.s)) {
                const dot = path.indexOf('.');
                if (dot <= 0) continue;
                const id = path.slice(0, dot);
                const key = path.slice(dot + 1);
                const feature = base.features[id];
                if (feature && Object.prototype.hasOwnProperty.call(feature.settings, key) && value !== undefined && value !== null) {
                    feature.settings[key] = value;
                }
            }
        }
        base.booru_meta_only = base.features['booru-meta-only'].enabled;
        return base;
    }

    async load() {
        try {
            const settings = await window.app.apiCall('/api/admin/settings');
            this.config = AdminToolkit.normalizeConfig(settings && settings.toolkit);
            this.render();
            this.bind();
            window.unsavedChanges?.markFormClean('admin-toolkit');
        } catch (error) {
            console.error('AdminToolkit: failed to load settings', error);
            const root = document.getElementById('toolkit-groups');
            if (root) {
                root.innerHTML = '<div class="surface p-2 sm:p-6 border mb-4 text-xs text-danger">Could not load Toolkit settings.</div>';
            }
        }
    }

    bind() {
        if (this._bound) return;
        this._bound = true;
        const form = document.getElementById('toolkit-settings-form');
        if (form) {
            form.addEventListener('submit', (event) => {
                event.preventDefault();
                this.save();
            });
        }
        const reset = document.getElementById('toolkit-reset-btn');
        if (reset) {
            reset.addEventListener('click', () => this.reset());
        }
        const root = document.getElementById('toolkit-groups');
        if (root) {
            root.addEventListener('change', (event) => this.onFieldEvent(event, true));
            root.addEventListener('input', (event) => this.onFieldEvent(event, false));
        }
    }

    render() {
        const root = document.getElementById('toolkit-groups');
        if (!root || !this.config) return;
        const esc = (value) => String(value == null ? '' : value)
            .replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;')
            .replace(/"/g, '&quot;').replace(/'/g, '&#39;');
        root.innerHTML = '';
        for (const group of TOOLKIT_FEATURE_GROUPS) {
            const card = document.createElement('div');
            card.className = 'surface p-2 sm:p-6 border mb-4';
            const heading = document.createElement('h2');
            heading.className = 'text-base font-bold mb-4 pb-3 border-b';
            heading.textContent = group.name;
            card.appendChild(heading);
            if (group.description) {
                const desc = document.createElement('p');
                desc.className = 'text-xs text-secondary mb-4';
                desc.textContent = group.description;
                card.appendChild(desc);
            }
            for (const feature of group.features) {
                const state = this.config.features[feature.id] || { enabled: true, settings: {} };
                const box = document.createElement('div');
                box.className = 'bg p-4 border mb-3';
                let html =
                    '<label class="flex items-center gap-2 cursor-pointer">' +
                        `<input type="checkbox" class="w-4 h-4 accent-primary" data-toolkit-feature="${esc(feature.id)}" data-toolkit-field="enabled"${state.enabled ? ' checked' : ''}>` +
                        `<span class="text-xs font-bold">${esc(feature.label)}</span>` +
                    '</label>';
                if (feature.description) {
                    html += `<p class="text-xs text-secondary opacity-70 mt-1 ml-6">${esc(feature.description)}</p>`;
                }
                if (feature.settings && feature.settings.length) {
                    html += '<div class="grid grid-cols-1 sm:grid-cols-2 gap-3 mt-3 ml-6">';
                    for (const spec of feature.settings) {
                        const value = state.settings[spec.key] !== undefined ? state.settings[spec.key] : spec.default;
                        if (spec.type === 'select') {
                            html +=
                                '<div>' +
                                    `<label class="block text-[10px] font-bold uppercase tracking-wider mb-1 opacity-70">${esc(spec.label)}</label>` +
                                    `<select data-toolkit-feature="${esc(feature.id)}" data-toolkit-setting="${esc(spec.key)}" data-toolkit-type="select" class="w-full bg px-3 py-2 border text-xs focus:outline-none hover:border-primary transition-colors focus:border-primary">` +
                                        spec.options.map((option) =>
                                            `<option value="${esc(option.value)}"${String(option.value) === String(value) ? ' selected' : ''}>${esc(option.label)}</option>`
                                        ).join('') +
                                    '</select>' +
                                '</div>';
                        } else if (spec.type === 'range') {
                            html +=
                                '<div>' +
                                    `<label class="block text-[10px] font-bold uppercase tracking-wider mb-1 opacity-70">${esc(spec.label)}</label>` +
                                    '<div class="flex items-center gap-3">' +
                                        `<input type="range" min="${esc(spec.min)}" max="${esc(spec.max)}" step="${esc(spec.step)}" value="${esc(value)}" data-toolkit-feature="${esc(feature.id)}" data-toolkit-setting="${esc(spec.key)}" data-toolkit-type="range" class="flex-1 accent-primary cursor-pointer">` +
                                        `<span class="text-xs font-mono w-10 text-right" data-toolkit-output="${esc(feature.id)}:${esc(spec.key)}">${esc(value)}${esc(spec.unit || '')}</span>` +
                                    '</div>' +
                                '</div>';
                        }
                    }
                    html += '</div>';
                }
                box.innerHTML = html;
                card.appendChild(box);
            }
            root.appendChild(card);
        }
    }

    onFieldEvent(event, commit) {
        const el = event.target;
        if (!el || !el.dataset) return;
        const featureId = el.dataset.toolkitFeature;
        if (!featureId) return;
        const feature = this.config.features[featureId];
        if (!feature) return;

        if (el.dataset.toolkitField === 'enabled') {
            if (!commit) return;
            feature.enabled = !!el.checked;
            if (featureId === 'booru-meta-only') this.config.booru_meta_only = feature.enabled;
            return;
        }
        const key = el.dataset.toolkitSetting;
        if (!key) return;
        const type = el.dataset.toolkitType;
        let value = el.value;
        if (type === 'range') {
            value = Number(value);
            const output = document.querySelector(`[data-toolkit-output="${featureId}:${key}"]`);
            if (output) {
                const spec = (TOOLKIT_FEATURE_GROUPS.flatMap(g => g.features)
                    .find(f => f.id === featureId)?.settings || []).find(s => s.key === key);
                output.textContent = String(value) + ((spec && spec.unit) || '');
            }
        }
        feature.settings[key] = value;
    }

    async save() {
        if (!this.config) return;
        try {
            await window.app.apiCall('/api/admin/settings', {
                method: 'PATCH',
                body: JSON.stringify({ toolkit: this.config }),
            });
            window.dispatchEvent(new CustomEvent('blombooru-toolkit-save', { detail: this.config }));
            window.unsavedChanges?.markFormClean('admin-toolkit');
            window.app.showNotification(window.i18n.t('notifications.admin.settings_updated'), 'success');
        } catch (error) {
            window.app.showNotification(error.message, 'error', window.i18n.t('notifications.admin.error_saving_settings'));
        }
    }

    async reset() {
        if (!window.confirm('Reset Toolkit settings to defaults?')) return;
        this.config = AdminToolkit.defaultConfig();
        this.render();
        await this.save();
    }
}

