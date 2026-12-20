// Forgot password page: request a reset token (written to
// password-reset-token.txt in the server data directory), then redeem it.
(function () {
    if (typeof document === 'undefined') {
        return;
    }

    function showStatus(el, message, ok) {
        if (!el) return;
        el.style.display = 'block';
        el.textContent = message;
        el.className = (ok ? 'text-success' : 'text-danger') + ' tag-text p-3 mb-4 text-xs';
    }

    async function postJson(url, body) {
        const response = await fetch(url, {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify(body),
        });
        const data = await response.json().catch(() => ({}));
        return { ok: response.ok, data };
    }

    const requestForm = document.getElementById('request-reset-form');
    const requestStatus = document.getElementById('request-status');
    const requestBtn = document.getElementById('request-reset-btn');
    const requestUsername = document.getElementById('fr-request-username');

    if (requestForm) {
        requestForm.addEventListener('submit', async (e) => {
            e.preventDefault();
            if (requestBtn) requestBtn.disabled = true;
            try {
                const { ok, data } = await postJson('/api/admin/request-password-reset', {
                    username: requestUsername ? requestUsername.value.trim() : '',
                });
                if (ok) {
                    showStatus(requestStatus, data.message || 'If an account with that username exists, a reset token has been written to the server data directory.', true);
                } else {
                    showStatus(requestStatus, data.detail || 'Failed to request a reset token.', false);
                }
            } catch (err) {
                showStatus(requestStatus, 'An error occurred. Please try again.', false);
            } finally {
                if (requestBtn) requestBtn.disabled = false;
            }
        });
    }

    const resetForm = document.getElementById('reset-password-form');
    const resetStatus = document.getElementById('reset-status');
    const resetBtn = document.getElementById('reset-password-btn');

    if (resetForm) {
        resetForm.addEventListener('submit', async (e) => {
            e.preventDefault();
            const username = document.getElementById('fr-username');
            const token = document.getElementById('fr-token');
            const password = document.getElementById('fr-password');
            const confirm = document.getElementById('fr-password-confirm');

            if (password && confirm && password.value !== confirm.value) {
                showStatus(resetStatus, 'Passwords do not match.', false);
                return;
            }

            if (resetBtn) resetBtn.disabled = true;
            try {
                const { ok, data } = await postJson('/api/admin/reset-password', {
                    username: username ? username.value.trim() : '',
                    token: token ? token.value.trim() : '',
                    new_password: password ? password.value : '',
                });
                if (ok) {
                    showStatus(resetStatus, data.message || 'Password reset successful. You can now log in with your new password.', true);
                    if (token) token.value = '';
                    if (password) password.value = '';
                    if (confirm) confirm.value = '';
                } else {
                    showStatus(resetStatus, data.detail || 'Failed to reset password.', false);
                }
            } catch (err) {
                showStatus(resetStatus, 'An error occurred. Please try again.', false);
            } finally {
                if (resetBtn) resetBtn.disabled = false;
            }
        });
    }
})();
