import 'package:flutter/material.dart';

/// Refined BEAM Slate-Teal color tokens.
abstract final class BeamColors {
  static const Color tealPrimary = Color(0xFF0D9488);
  static const Color tealAccent = Color(0xFF14B8A6);
  static const Color tealBright = Color(0xFF2DD4BF);
  static const Color tealSoftContainer = Color(0xFFCCFBF1);
  static const Color tealDeepContainer = Color(0xFF115E59);

  static const Color slateDarkBg = Color(0xFF0B0F14);
  static const Color slateDarkSurface = Color(0xFF12161B);
  static const Color slateDarkElevated = Color(0xFF1A212B);
  static const Color slateDarkBorder = Color(0x26FFFFFF);

  static const Color slateLightBg = Color(0xFFF8FAFC);
  static const Color slateLightSurface = Color(0xFFFFFFFF);
  static const Color slateLightElevated = Color(0xFFF1F5F9);
  static const Color slateLightBorder = Color(0x1F0F172A);

  static const Color statusOnline = Color(0xFF10B981);
  static const Color statusStandby = Color(0xFFF59E0B);
  static const Color statusError = Color(0xFFEF4444);
}

/// BEAM Material 3 theme helpers compatible with `app/lib/config/theme.dart`.
abstract final class BeamTheme {
  static const double cardRadius = 14.0;
  static const double glassRadius = 20.0;
  static const double controlRadius = 10.0;
  static const double pillRadius = 999.0;

  static const List<FontFeature> tabularFigures = [
    FontFeature.tabularFigures(),
  ];

  static ColorScheme lightColorScheme() {
    return ColorScheme.fromSeed(
      seedColor: BeamColors.tealPrimary,
      brightness: Brightness.light,
    ).copyWith(
      primary: BeamColors.tealPrimary,
      onPrimary: Colors.white,
      primaryContainer: BeamColors.tealSoftContainer,
      onPrimaryContainer: const Color(0xFF042F2E),
      secondary: const Color(0xFF0F766E),
      surface: BeamColors.slateLightSurface,
      surfaceContainerHighest: BeamColors.slateLightElevated,
      outlineVariant: BeamColors.slateLightBorder,
    );
  }

  static ColorScheme darkColorScheme() {
    return ColorScheme.fromSeed(
      seedColor: BeamColors.tealPrimary,
      brightness: Brightness.dark,
    ).copyWith(
      primary: BeamColors.tealAccent,
      onPrimary: const Color(0xFF042F2E),
      primaryContainer: BeamColors.tealDeepContainer,
      onPrimaryContainer: BeamColors.tealSoftContainer,
      secondary: BeamColors.tealBright,
      surface: BeamColors.slateDarkSurface,
      surfaceContainerHighest: BeamColors.slateDarkElevated,
      outlineVariant: BeamColors.slateDarkBorder,
    );
  }

  /// Applies BEAM Slate-Teal card, border, and TV focus-ring refinements onto an existing [ThemeData].
  static ThemeData applyBeamTokens(ThemeData base, {bool isTv = false}) {
    final isDark = base.brightness == Brightness.dark;
    final scheme = isDark ? darkColorScheme() : lightColorScheme();
    final borderColor = isDark
        ? BeamColors.slateDarkBorder
        : BeamColors.slateLightBorder;

    return base.copyWith(
      colorScheme: scheme,
      scaffoldBackgroundColor: isDark
          ? BeamColors.slateDarkBg
          : BeamColors.slateLightBg,
      cardTheme: CardThemeData(
        color: scheme.surface,
        elevation: 0,
        margin: EdgeInsets.zero,
        shape: RoundedRectangleBorder(
          borderRadius: BorderRadius.circular(cardRadius),
          side: BorderSide(color: borderColor, width: 1),
        ),
      ),
      filledButtonTheme: FilledButtonThemeData(
        style: FilledButton.styleFrom(
          backgroundColor: scheme.primary,
          foregroundColor: scheme.onPrimary,
          shape: RoundedRectangleBorder(
            borderRadius: BorderRadius.circular(controlRadius),
          ),
          padding: EdgeInsets.symmetric(
            horizontal: isTv ? 24 : 18,
            vertical: isTv ? 14 : 12,
          ),
        ),
      ),
      outlinedButtonTheme: OutlinedButtonThemeData(
        style: OutlinedButton.styleFrom(
          shape: RoundedRectangleBorder(
            borderRadius: BorderRadius.circular(controlRadius),
          ),
          side: BorderSide(color: borderColor),
          padding: EdgeInsets.symmetric(
            horizontal: isTv ? 20 : 16,
            vertical: isTv ? 12 : 10,
          ),
        ),
      ),
      focusColor: BeamColors.tealBright.withValues(alpha: isTv ? 0.20 : 0.12),
    );
  }

  static BoxDecoration cardDecoration(
    BuildContext context, {
    bool focused = false,
  }) {
    final isDark = Theme.of(context).brightness == Brightness.dark;
    final surface = isDark
        ? BeamColors.slateDarkSurface
        : BeamColors.slateLightSurface;
    final border = focused
        ? BeamColors.tealBright
        : (isDark ? BeamColors.slateDarkBorder : BeamColors.slateLightBorder);

    return BoxDecoration(
      color: focused
          ? Color.alphaBlend(
              BeamColors.tealBright.withValues(alpha: 0.08),
              surface,
            )
          : surface,
      borderRadius: BorderRadius.circular(cardRadius),
      border: Border.all(color: border, width: focused ? 2.5 : 1.0),
    );
  }

  /// Frosted-glass panel decoration with dark translucent Slate, luminous teal hairline border, and subtle glow.
  static BoxDecoration glassDecoration({
    double radius = glassRadius,
    Color? borderColor,
    double borderWidth = 1.0,
    bool glow = true,
  }) {
    final effectiveBorder = borderColor ?? BeamColors.tealAccent.withValues(alpha: 0.45);
    return BoxDecoration(
      gradient: const LinearGradient(
        begin: Alignment.topLeft,
        end: Alignment.bottomRight,
        colors: [
          Color(0xD90F172A),
          Color(0xE6131E29),
        ],
      ),
      borderRadius: BorderRadius.circular(radius),
      border: Border.all(color: effectiveBorder, width: borderWidth),
      boxShadow: [
        BoxShadow(
          color: Colors.black.withValues(alpha: 0.48),
          blurRadius: 28,
          offset: const Offset(0, 12),
        ),
        if (glow)
          BoxShadow(
            color: BeamColors.tealAccent.withValues(alpha: 0.16),
            blurRadius: 24,
            spreadRadius: -4,
          ),
      ],
    );
  }
}
