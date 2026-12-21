// Shared star-rating rendering: 5 stars with per-star fill fraction
// (half-star aware). Used read-only on gallery thumbnails and as the
// interactive input on the media page. The shared rating itself lives
// server-side in blombooru_media_stars (one value per media).
window.StarRating = {
    STAR_PATH: 'M12 17.27L18.18 21l-1.64-7.03L22 9.24l-7.19-.61L12 2 9.19 8.63 2 9.24l5.46 4.73L5.82 21z',

    starSvg(cls) {
        return `<svg class="${cls}" viewBox="0 0 24 24" aria-hidden="true" focusable="false"><path d="${this.STAR_PATH}"></path></svg>`;
    },

    render(value, options = {}) {
        const size = options.size || 20;
        const v = Math.min(5, Math.max(0, (typeof value === 'number' && isFinite(value)) ? value : 0));
        let html = `<span class="star-rating" role="img" aria-label="${v} / 5" style="--star-size:${size}px">`;
        for (let i = 0; i < 5; i++) {
            const pct = Math.min(100, Math.max(0, (v - i) * 100));
            html += `<span class="star" data-star-index="${i}">${this.starSvg('star-base')}`
                + `<span class="star-fill" style="width:${pct}%">${this.starSvg('star-filled')}</span></span>`;
        }
        return html + '</span>';
    },

    // Half-star hit testing: left half of star i -> i+0.5, right half -> i+1.
    valueFromEvent(container, event) {
        const star = event.target.closest('.star');
        if (!star || !container.contains(star)) return null;
        const rect = star.getBoundingClientRect();
        if (!rect.width) return null;
        const index = parseInt(star.dataset.starIndex, 10);
        if (isNaN(index)) return null;
        const fraction = (event.clientX - rect.left) / rect.width;
        return fraction < 0.5 ? index + 0.5 : index + 1;
    }
};
