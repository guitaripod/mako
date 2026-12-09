-- 056: PixiePocket's Standard tier moves from Nano Banana 2.1 to Nano Banana 3 (released 2026-12-08 at 2.1's
-- $0.0336 per 1K image, so an edit still costs the same 21 credits), with 2.1 behind it for a request Google
-- refuses on 3 and GPT Image 2 at medium behind that. Max, the free start's chain on FLUX.2 klein, and every
-- balance stay as they are. Deploy the code that knows gemini-nano-banana-3 first; the old code answers it as
-- an unsupported model. Safe to repeat.
UPDATE image_tiers
SET chain = '["gemini-nano-banana-3", "gemini-nano-banana-2.1", "gpt-image-2:medium"]'
WHERE app_id = 'pixie' AND tier = 'standard';
