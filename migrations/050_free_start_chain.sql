-- The free start's pictures come from the cheapest model, not the one a credit buys (migration 035): a runway-funded
-- request is a demo of the app, and FLUX.2 klein 4B on Workers AI costs about a hundredth of Gemini's price.
-- `free_chain` is the chain such a request is served by; NULL keeps the tier's own chain for everyone.

ALTER TABLE image_tiers ADD COLUMN free_chain TEXT;

UPDATE image_tiers
SET free_chain = '["@cf/black-forest-labs/flux-2-klein-4b"]'
WHERE app_id = 'pixie' AND tier = 'standard';
