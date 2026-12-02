# ADR 0003: Integer money and quantity

Status: accepted

All prices, cash amounts, and quantities use signed 64-bit integers. Product metadata
defines tick size, lot size, and display scale. Floating point is forbidden in domain
state and matching calculations. FIX decimal values are converted at the protocol
boundary with exact conversion.
