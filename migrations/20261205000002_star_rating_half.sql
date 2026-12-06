ALTER TABLE media ALTER COLUMN star_rating TYPE REAL USING star_rating::real;
ALTER TABLE media ADD CONSTRAINT media_star_rating_half_step CHECK ((star_rating * 2) = floor(star_rating * 2));
