-- Jour d'ancrage de la facturation d'un service (1–31) : évite la dérive des échéances de fin de
-- mois (31/01 -> 28/02 -> 31/03 au lieu de 28/03). Renseigné à l'activation (premier paiement).
ALTER TABLE services ADD COLUMN IF NOT EXISTS billing_day SMALLINT;
UPDATE services SET billing_day = EXTRACT(DAY FROM next_due)::SMALLINT WHERE billing_day IS NULL AND next_due IS NOT NULL;
