-- Never classify by aspect ratio or a caption alone. Camera shots and
-- videos stay in Library even if the filename resembles a screen capture.
SELECT id FROM assets
WHERE type = 'photo' AND NOT archived AND NOT locked AND trashed_at IS NULL
  AND camera IS NULL AND lat IS NULL AND lon IS NULL
  AND (exif IS NULL OR exif = '{}'::jsonb)
  AND (
    orig_name ~* '^(screenshot|screen shot|bildschirmfoto|bildschirmaufnahme)[ _-]+[0-9]{4}[-_ .]?[0-9]{2}[-_ .]?[0-9]{2}.*[.](png|jpe?g|heic|webp)$'
    OR (orig_name ~* '^IMG_[0-9]{4,}[.]png$'
        AND (least(width,height), greatest(width,height)) IN (
            (640,1136),(750,1334),(828,1792),(1080,1920),(1125,2436),
            (1170,2532),(1179,2556),(1206,2622),(1242,2208),(1242,2688),
            (1284,2778),(1290,2796),(1320,2868)
        ))
  )
ORDER BY id
